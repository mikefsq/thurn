//! Outline, navigation, keys and dragging through a real window.
use super::*;
use super::editor_tests::{Desk, child, day, task};
use cal::Workflow;
use i_slint_backend_testing::ElementHandle;
use slint::{Model as _, platform::{Key, PointerEventButton, WindowEvent}};

fn named(title: &str) -> TaskEdit { TaskEdit { title: Some(title.into()), ..Default::default() } }

impl Desk {
    fn outline(&self) -> Outline<'_> { self.w.window.global() }
    fn drag(&self) -> TaskDrag<'_> { self.w.window.global() }
    fn titles(&self) -> Vec<String> {
        let m = self.w.model();
        self.w.visible.borrow().iter().flatten().map(|&i| m.items[i].task.summary.clone()).collect()
    }
    fn row(&self, title: &str) -> usize {
        let m = self.w.model();
        self.w.visible.borrow().iter().position(|v| v.is_some_and(|i| m.items[i].task.summary == title))
            .unwrap_or_else(|| panic!("no row {title}: {}", self.w.status()))
    }
    fn pick(&self, title: &str) {
        self.w.select_row(self.row(title));
        self.w.focus_selection();
        self.s.settle();
    }
    fn chosen(&self) -> Vec<String> {
        let m = self.w.model();
        self.w.selected().iter().map(|&i| m.items[i].task.summary.clone()).collect()
    }
    fn key(&self, text: impl Into<SharedString>, held: &[Key]) {
        self.s.key(&self.w.window, text, held);
        self.settle();
    }
    fn write(&self, text: &str, another: bool) {
        self.outline().set_entry_text(text.into());
        self.w.save_row(another);
        self.w.save_row(another);
        self.settle();
        assert_eq!(self.w.entry.borrow().is_some(), another, "{}", self.w.status());
    }
    /// Drag the selected row over a target and let go.
    fn drop_at(&self, from: &str, target: &str, fraction: f32) -> bool {
        self.w.drag.pressed.set(self.row(from));
        let ui = self.drag();
        let ok = ui.invoke_over(target.into(), fraction);
        if ok { ui.invoke_drop(target.into(), fraction); }
        ui.invoke_finished();
        self.settle();
        self.s.settle();
        ok
    }
    fn parent(&self, title: &str) -> Option<String> {
        let m = self.w.model();
        let i = m.items.iter().position(|r| r.task.summary == title).unwrap();
        m.context[i].parent.map(|p| m.items[p].task.summary.clone())
    }
}

#[test]
fn inbox_shortcuts_edit_one_draft_and_advance_once() -> Result<()> {
    let d = Desk::new(&["Work"], |d| vec![
        task(&d.lists[0], "Launch", Default::default(), Workflow { project: true, ..Default::default() }),
        task(&d.lists[0], "Estimate", Default::default(), Workflow { inbox: true, ..Default::default() }),
        task(&d.lists[0], "Invoice", Default::default(), Workflow { inbox: true, ..Default::default() }),
    ])?;
    let (w, s, e) = (&d.w, &d.s, d.editor());
    d.view("Inbox");
    d.pick("Estimate");
    w.show_details();
    s.click(&w.window, "Skip");
    assert_eq!(d.chosen(), ["Invoice"]);
    s.click(&w.window, "Skip");
    assert_eq!(d.chosen(), ["Estimate"]);
    d.key("p", &[]);
    assert!(d.picker().get_open());
    for c in "Launch".chars() { d.key(c.to_string(), &[]); }
    d.key(Key::Return, &[]);
    assert_eq!(e.get_form().project, "Launch");
    assert!(w.dirty.get() && w.outline_focused());
    d.key("t", &[]);
    assert!(d.picker().get_open());
    for c in "Alex".chars() { d.key(c.to_string(), &[]); }
    d.key(Key::Return, &[]);
    d.key(Key::Return, &[Key::Control]);
    assert!(w.outline_focused() && !w.picking.get());
    d.key("P", &[Key::Shift]);
    assert!(w.picking.get());
    s.click(&w.window, "Apply");
    assert!(!e.get_form().planned.unset);
    d.outline().invoke_date(d.row("Estimate") as i32, true, 10., 10.);
    assert!(w.picking.get());
    d.key(Key::Escape, &[]);
    d.key("d", &[]);
    assert!(w.picking.get());
    d.key(Key::Escape, &[]);
    s.click(&w.window, "Due Tomorrow");
    assert!(w.undo.is_empty() && d.item("Estimate").workflow.inbox);
    assert!(d.item("Estimate").task.parent.is_none());
    s.shot(&w.window, "inbox-ready");
    d.key("O", &[Key::Control, Key::Shift]);
    assert_eq!(d.chosen(), ["Invoice"], "{}", w.status());
    assert!(w.outline_focused());
    let task = d.item("Estimate");
    assert!(!task.workflow.inbox && !task.finished());
    assert_eq!(d.parent("Estimate").as_deref(), Some("Launch"));
    assert_eq!(task.task.categories, ["Alex"]);
    assert_eq!(task.planned(), Some(day(0)));
    assert_eq!(task.task.deadline, Some(TaskDate::Day(day(1))));
    assert_eq!(w.undo.len(), 1);
    d.key("z", &[Key::Control]);
    let original = d.item("Estimate");
    assert!(original.workflow.inbox && original.task.parent.is_none() && original.task.categories.is_empty());
    assert!(original.planned().is_none() && original.task.deadline.is_none());

    // With the inspector hidden, outline commands still work as immediate edits.
    d.pick("Estimate");
    w.act("toggle-details");
    assert!(!w.window.global::<TaskShell>().get_show_details());
    d.key("p", &[]);
    for c in "Launch".chars() { d.key(c.to_string(), &[]); }
    d.key(Key::Return, &[]);
    assert!(!w.dirty.get() && !d.item("Estimate").workflow.inbox);
    assert_eq!(d.parent("Estimate").as_deref(), Some("Launch"));
    Ok(())
}

#[test]
fn keys_enter_nest_rename_and_undo() -> Result<()> {
    let d = Desk::new(&["Work"], |d| vec![task(&d.lists[0], "First", Default::default(), Workflow::default())])?;
    let w = &d.w;
    d.view(&d.lists[0].task_list_id().id.to_string());
    d.pick("First");
    d.key(Key::Return, &[]);
    for title in ["Second", "Third", "Fourth"] { d.write(title, title != "Fourth"); }
    assert_eq!(d.titles(), ["First", "Second", "Third", "Fourth"]);
    d.key(Key::Return, &[Key::Shift]);
    d.write("Child", false);
    assert_eq!(d.parent("Child").as_deref(), Some("Fourth"));
    d.key(Key::LeftArrow, &[Key::Alt]);
    assert_eq!(d.parent("Child"), None, "{}", w.status());
    d.key("z", &[Key::Control]);
    assert_eq!(d.parent("Child").as_deref(), Some("Fourth"));
    d.pick("Fourth");
    d.key(Key::UpArrow, &[Key::Alt]);
    assert_eq!(d.titles(), ["First", "Second", "Fourth", "Child", "Third"], "{}", w.status());
    d.key(Key::DownArrow, &[Key::Alt]);
    d.key(Key::RightArrow, &[Key::Alt]);
    assert_eq!(d.parent("Fourth").as_deref(), Some("Third"), "{}", w.status());
    // The title editor survives a refresh, Ctrl+S saves it.
    d.pick("Second");
    d.key(Key::F2, &[]);
    d.key("a", &[Key::Control]);
    for c in "Two".chars() { d.key(c, &[]); }
    w.reload();
    d.s.shot(&w.window, "inline-title");
    d.key("s", &[Key::Control]);
    assert_eq!(d.titles()[1], "Two", "{}", w.status());
    d.key("z", &[Key::Control]);
    assert_eq!(d.titles()[1], "Second");
    d.key(Key::F2, &[]);
    d.key(Key::Escape, &[]);
    assert!(!w.dirty.get() && !w.inline_edit.get());
    d.pick("Second");
    d.key(Key::Return, &[Key::Control]);
    assert!(d.item("Second").task.done, "{}", w.status());
    d.key(Key::Return, &[Key::Control]);
    assert!(!d.item("Second").task.done);
    d.key(Key::DownArrow, &[Key::Shift]);
    assert_eq!(d.chosen().len(), 2);
    d.key("a", &[Key::Control]);
    assert_eq!(d.chosen().len(), 5);
    d.pick("Second");
    d.key("f", &[Key::Meta]);
    assert!(!d.item("Second").workflow.flagged);
    d.key("f", &[]);
    assert!(d.item("Second").workflow.flagged);
    Ok(())
}

#[test]
fn paste_adds_all_tasks_or_none() -> Result<()> {
    let d = Desk::new(&["Work"], |d| ["First", "Last"].iter().map(|t| task(&d.lists[0], t, Default::default(), Workflow::default())).collect())?;
    let w = &d.w;
    d.view(&d.lists[0].task_list_id().id.to_string());
    d.pick("First");
    w.add_row(false, Some("A\n\nB\r\nC"));
    d.s.settle();
    assert_eq!(d.outline().get_entry_add(), "Add 3 tasks");
    d.s.shot(&w.window, "entry");
    let anchor = d.item("First");
    let changed = Workflow { flagged: true, ..anchor.workflow.clone() };
    let change = cal::save_tasks(&d.s.gui.paths, &d.s.gui.cfg(), &[TaskAction::Edit(Box::new(anchor), TaskEdit::default(), changed)])?;
    w.save_row(false);
    d.settle();
    assert!(w.entry.borrow().is_some() && w.status().contains("Destination changed"), "{}", w.status());
    assert_eq!(cal::task_items(&d.s.db, &d.lists)?.len(), 2);
    change.undo_local(&d.s.gui.paths)?;
    w.save_row(false);
    d.settle();
    assert_eq!(d.titles(), ["First", "A", "B", "C", "Last"], "{}", w.status());
    d.key("z", &[Key::Control]);
    assert_eq!(d.titles(), ["First", "Last"]);
    Ok(())
}

#[test]
fn outline_folds_searches_and_opens_its_menu() -> Result<()> {
    let d = Desk::new(&["Work"], |d| vec![
        task(&d.lists[0], "Trip", Default::default(), Workflow { project: true, ..Default::default() }),
    ])?;
    let (s, w) = (&d.s, &d.w);
    let parent = d.item("Trip").task.binding;
    d.store(&[
        task(&d.lists[0], "Pack", TaskEdit { categories: Some(vec!["release".into()]), deadline: Some(Some(TaskDate::Day(day(0)))), ..child(&parent) }, Workflow::default()),
        task(&d.lists[0], "Visa", child(&parent), Workflow::default()),
    ])?;
    s.shot(&w.window, "tasks");
    d.pick("Pack");
    s.click(&w.window, "Collapse subtasks");
    assert_eq!((d.titles(), d.chosen()), (vec!["Trip".into()], vec!["Trip".into()]));
    w.set_search("pack");
    s.settle();
    assert_eq!(d.titles(), ["Trip", "Pack"]);
    assert!(!w.manual());
    w.set_search("");
    s.settle();
    s.click(&w.window, "Expand subtasks");
    assert_eq!(d.titles().len(), 3);
    ElementHandle::find_by_accessible_label(&w.window, "release").find(|e| e.accessible_description().as_deref() == Some("Filter by release")).unwrap()
        .mock_single_click(PointerEventButton::Left);
    s.settle();
    assert_eq!(w.search_text(), "tag:release");
    w.set_search("");
    s.settle();
    // Secondary click selects the row and shows its menu.
    let row = ElementHandle::find_by_element_type_name(&w.window, "OutlineRow").nth(d.row("Visa")).unwrap();
    row.mock_single_click(PointerEventButton::Right);
    s.settle();
    assert_eq!(d.chosen(), ["Visa"]);
    let menu: Vec<_> = d.outline().get_menu().iter().map(String::from).collect();
    assert_eq!(menu, ["Show Details", "Show in Projects", "Assign Project…", "Assign Tags…", "Reveal in List", "Edit Title", "Add Below",
        "Paste as Tasks…", "Add Subtask", "Complete", "Flag", "Set Plan…", "Set Deadline…", "Plan for Today", "Move to List…", "Delete…"]);
    s.shot(&w.window, "tasks-menu");
    s.key(&w.window, Key::Escape, &[]);
    ElementHandle::find_by_accessible_label(&w.window, "Due Today").next().unwrap().mock_single_click(PointerEventButton::Right);
    s.settle();
    assert_eq!(d.chosen(), ["Pack"]);
    assert!(d.outline().get_menu().iter().any(|t| t == "Show in Tags · release"));
    s.shot(&w.window, "tasks-menu-button");
    s.key(&w.window, Key::Escape, &[]);
    ElementHandle::find_by_element_type_name(&w.window, "OutlineRow").nth(d.row("Visa")).unwrap()
        .query_descendants().match_type_name("CheckBox").find_first().unwrap().mock_single_click(PointerEventButton::Right);
    s.settle();
    assert!(d.chosen() == ["Visa"] && d.outline().get_menu().iter().any(|t| t == "Complete"));
    s.key(&w.window, Key::Escape, &[]);
    row.mock_single_click(PointerEventButton::Right);
    s.settle();
    s.click(&w.window, if cfg!(target_os = "macos") { "Flag\u{2063}    F" } else { "Flag    F" });
    d.settle();
    assert!(d.item("Visa").workflow.flagged, "{}", w.status());
    // The project opens from the navigation.
    w.complete(&[w.model().items.iter().position(|r| r.task.summary == "Trip").unwrap()], true, false);
    d.settle();
    assert!(d.item("Trip").finished());
    w.undo();
    d.settle();
    assert!(!d.item("Trip").finished());
    Ok(())
}

#[test]
fn view_menu_and_inline_planning() -> Result<()> {
    let d = Desk::new(&["Work"], |d| vec![
        task(&d.lists[0], "Pack", Default::default(), Workflow::default()),
    ])?;
    let (s, w) = (&d.s, &d.w);
    d.pick("Pack");
    s.click(&w.window, "View");
    s.shot(&w.window, "view-menu");
    s.click(&w.window, "Sort by deadline");
    assert_eq!(w.sort(), 1);
    s.click(&w.window, "View · Deadline");
    s.click(&w.window, "Compact rows");
    assert!(d.outline().get_compact());
    s.click(&w.window, "View · Deadline");
    s.click(&w.window, "Compact rows");
    assert!(!d.outline().get_compact());
    s.click(&w.window, "Plan…");
    s.click(&w.window, "Tomorrow");
    s.click(&w.window, "Apply");
    d.settle();
    assert_eq!(d.item("Pack").planned(), Some(day(1)));
    s.click(&w.window, "Undo");
    d.settle();
    assert_eq!(d.item("Pack").planned(), None);
    assert!(!w.window.global::<TaskShell>().get_can_undo());
    Ok(())
}

#[test]
fn refresh_keeps_place_and_selection() -> Result<()> {
    let d = Desk::new(&["Work"], |d| (0..200).map(|i| task(&d.lists[0], &format!("Task {i:03}"), TaskEdit { order: Some(i * 1024), ..Default::default() }, Workflow::default())).collect())?;
    let w = &d.w;
    // Rows get their place when the window paints.
    let top = || {
        for _ in 0..4 {
            w.window.window().take_snapshot().unwrap();
            d.s.settle();
        }
        let (place, offset) = w.top().unwrap();
        (w.model().items.iter().find(|r| r.id() == place.id).unwrap().task.summary.clone(), offset)
    };
    top();
    d.pick("Task 103");
    top();
    w.select_rows([103, 105]);
    let ids = w.selected_ids();
    w.pin(100, 6.);
    assert_eq!(top(), ("Task 100".into(), 6.));
    d.store(&[task(&d.lists[0], "Ahead", TaskEdit { order: Some(-1024), ..Default::default() }, Workflow::default())])?;
    assert_eq!(w.selected_ids(), ids);
    assert_eq!(top(), ("Task 100".into(), 6.));
    // A drag near the lower edge scrolls.
    let drag = d.drag();
    w.drag.pressed.set(104);
    assert!(drag.invoke_over("row:101".into(), 0.1), "{}", w.status());
    let list = ElementHandle::find_by_element_type_name(&w.window, "OutlineList").next().unwrap();
    let (pos, size) = (list.absolute_position(), list.size());
    drag.set_pointer_x(pos.x + size.width / 2.);
    drag.set_pointer_y(pos.y + size.height - 10.);
    d.s.wait(|| top().0.as_str() > "Task 102");
    drag.invoke_finished();
    let end = top();
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(top(), end);
    Ok(())
}

#[test]
fn drops_nest_reorder_and_file() -> Result<()> {
    let d = Desk::new(&["Work", "Home"], |d| ["A", "B", "C"].iter().enumerate()
        .map(|(n, t)| task(&d.lists[0], t, TaskEdit { order: Some(n as i64 * 1024), ..Default::default() }, Workflow { project: n == 0, ..Default::default() })).collect())?;
    let (s, w) = (&d.s, &d.w);
    d.view(&d.lists[0].task_list_id().id.to_string());
    let row = |t: &str| format!("row:{}", d.row(t));
    assert!(d.drop_at("C", &row("A"), 0.5), "{}", w.status());
    assert_eq!(d.parent("C").as_deref(), Some("A"));
    assert!(!d.drop_at("A", &row("C"), 0.5), "a cycle");
    assert!(d.drop_at("C", &row("B"), 0.9));
    assert_eq!((d.parent("C"), d.titles()), (None, vec!["A".into(), "B".into(), "C".into()]));
    assert!(d.drop_at("C", &row("A"), 0.1));
    assert_eq!(d.titles(), ["C", "A", "B"]);
    // Hover shows the target and Escape ends the drag.
    w.drag.pressed.set(d.row("B"));
    assert!(d.drag().invoke_over(row("A").into(), 0.5));
    assert_eq!(w.status(), "Inside A · level 2 · 1 selected");
    s.shot(&w.window, "drag");
    w.refresh();
    assert!(w.refresh_deferred.get());
    d.key(Key::Escape, &[]);
    assert!(!d.drag().invoke_over(row("A").into(), 0.5));
    d.drag().invoke_finished();
    assert_eq!(w.status(), "Move cancelled.");
    // A closed branch opens under the pointer and closes again.
    assert!(d.drop_at("C", &row("A"), 0.5));
    w.prefs.borrow_mut().collapsed.insert(d.item("A").id());
    w.draw();
    w.drag.pressed.set(d.row("B"));
    assert!(d.drag().invoke_over(row("A").into(), 0.5));
    s.wait(|| d.titles().len() == 3);
    d.drag().invoke_finished();
    assert_eq!(d.titles(), ["A", "B"]);
    // Navigation targets.
    assert!(d.drop_at("B", "scope:Today", 0.));
    assert_eq!(d.item("B").planned(), Some(day(0)));
    assert!(d.drop_at("B", "scope:Flagged", 0.));
    assert!(d.item("B").workflow.flagged);
    assert!(d.drop_at("B", "scope:tag:phone", 0.));
    assert_eq!(d.item("B").task.categories, ["phone"]);
    assert!(d.drop_at("B", &format!("scope:project:{}", d.item("A").id()), 0.));
    assert_eq!(d.parent("B").as_deref(), Some("A"));
    w.undo();
    d.settle();
    let home = d.lists[1].task_list_id().id.to_string();
    assert!(d.drop_at("B", &format!("scope:{home}"), 0.), "{}", w.status());
    assert_eq!(d.item("B").task.calendar, d.lists[1].id);
    Ok(())
}

#[test]
fn pointer_drags_a_row() -> Result<()> {
    let d = Desk::new(&["Work"], |d| ["A", "B", "C"].iter().enumerate()
        .map(|(n, t)| task(&d.lists[0], t, TaskEdit { order: Some(n as i64 * 1024), ..Default::default() }, Workflow::default())).collect())?;
    d.view(&d.lists[0].task_list_id().id.to_string());
    let row = |t: &str| ElementHandle::find_by_element_type_name(&d.w.window, "OutlineRow").nth(d.row(t)).unwrap();
    let at = |t: &str, part: f32| {
        let r = row(t);
        let (p, size) = (r.absolute_position(), r.size());
        Point::new(p.x + size.width * 0.6, p.y + size.height * part)
    };
    let send = |event| { d.w.window.window().dispatch_event(event); d.s.settle(); };
    let (from, to) = (at("C", 0.5), at("A", 0.5));
    send(WindowEvent::PointerMoved { position: from });
    send(WindowEvent::PointerPressed { position: from, button: PointerEventButton::Left });
    for n in 1..=6 { send(WindowEvent::PointerMoved { position: Point::new(from.x, from.y + (to.y - from.y) * n as f32 / 6.) }); }
    d.s.shot(&d.w.window, "drag-pointer");
    send(WindowEvent::PointerReleased { position: to, button: PointerEventButton::Left });
    d.settle();
    assert_eq!(d.parent("C").as_deref(), Some("A"), "{}", d.w.status());
    assert!(!d.w.drag.active());
    Ok(())
}

#[test]
fn unified_projects_and_tags_keep_storage_optional() -> Result<()> {
    let d = Desk::new(&["Personal", "Work"], |d| {
        let project = |list: usize, name: &str| task(&d.lists[list], name,
            TaskEdit { categories: Some(vec!["Calls".into()]), ..Default::default() },
            Workflow { project: true, ..Default::default() });
        vec![project(0, "Travel"), project(1, "Launch"), project(0, "Review budget"), project(1, "Review budget")]
    })?;
    let (s, w) = (&d.s, &d.w);
    let nav = w.window.global::<TaskNav>();
    let labels = || nav.get_rows().iter().map(|r| r.text.to_string()).collect::<Vec<_>>();
    let a = d.item("Travel").id();
    let b = d.item("Launch").id();
    w.reorganize(|cat| {
        cat.folders.insert("shared".into(), "Planning".into());
        for id in [a, b] { cat.filing.insert(id, "shared".into()); }
    });
    d.view("Projects");
    assert_eq!(d.titles().len(), 4);
    let rows = labels();
    assert!(rows.iter().any(|r| r == "Storage Locations"));
    assert!(!rows.iter().any(|r| r == "Work" || r == "Personal"));
    assert!(rows.windows(3).any(|r| r == ["Planning", "Launch", "Travel"]));
    let details: HashSet<_> = nav.get_rows().iter().filter(|r| r.text == "Review budget").map(|r| r.detail.to_string()).collect();
    assert_eq!(details.len(), 2);
    assert!(details.iter().all(|label| !label.is_empty()));
    s.shot(&w.window, "combined-projects");
    s.click(&w.window, "Planning");
    let mut titles = d.titles();
    titles.sort();
    assert_eq!(titles, ["Launch", "Travel"]);
    s.click(&w.window, "Calls");
    assert_eq!(d.titles().len(), 4);
    s.click(&w.window, "Collapse Projects");
    s.click(&w.window, "Expand Storage Locations");
    assert!(labels().iter().any(|r| r == "Work"));
    s.click(&w.window, "Work");
    assert_eq!(d.titles().len(), 2);
    s.click(&w.window, "Projects");
    assert_eq!(d.titles().len(), 4);
    Ok(())
}

#[test]
fn navigation_views_and_way_back() -> Result<()> {
    let d = Desk::new(&["Work"], |d| {
        let tags = |t: &[&str]| Some(t.iter().map(|s| s.to_string()).collect());
        vec![
            task(&d.lists[0], "Renewal", Default::default(), Workflow { project: true, ..Default::default() }),
            task(&d.lists[0], "Estimate", TaskEdit { categories: tags(&["Phone", "Alex"]), planned: Some(Some(day(2))), deadline: Some(Some(TaskDate::Day(day(4)))), ..Default::default() }, Workflow { inbox: true, ..Default::default() }),
        ]
    })?;
    let (s, w) = (&d.s, &d.w);
    let nav = w.window.global::<TaskNav>();
    let labels: Vec<_> = nav.get_rows().iter().map(|r| r.text.to_string()).collect();
    for view in VIEWS { assert!(labels.iter().any(|l| l == view), "{view}: {labels:?}"); }
    s.click(&w.window, "Inbox");
    assert_eq!(d.titles(), ["Estimate"]);
    s.click(&w.window, "Upcoming");
    assert_eq!(d.titles(), ["Estimate", "Estimate"]);
    s.shot(&w.window, "upcoming");
    w.set_search("estimate");
    s.settle();
    w.select_row(w.visible.borrow().iter().rposition(Option::is_some).unwrap());
    let place = w.selected_places();
    w.show_project();
    assert_eq!(w.search_text(), "");
    w.go_back();
    s.settle();
    assert_eq!((w.search_text(), w.selected_places()), ("estimate".into(), place));
    w.set_search("");
    s.click(&w.window, "Tags");
    assert_eq!(d.titles().len(), 2);
    s.shot(&w.window, "tags");
    // A pending edit holds selection and rows.
    s.click(&w.window, "Projects");
    d.pick("Renewal");
    d.editor().invoke_typed("Title".into(), "Pending".into());
    let before = w.selected_ids();
    assert!(!w.select_rows([]));
    s.click(&w.window, "Inbox");
    assert_eq!(w.selected_ids(), before);
    w.cancel();
    Ok(())
}

#[test]
fn saved_views_keep_rules_and_order() -> Result<()> {
    let d = Desk::new(&["Work"], |d| ["Call Ann", "Write", "Call Bob"].iter().map(|t| task(&d.lists[0], t, Default::default(), Workflow::default())).collect())?;
    let (s, w) = (&d.s, &d.w);
    w.set_search("call");
    s.settle();
    w.save_view();
    let editor = s.window::<TaskViewWindow>();
    editor.invoke_add(0, false);
    editor.invoke_term(1, "is:open".into());
    editor.invoke_add(0, true);
    assert!(!editor.get_can_save());
    editor.invoke_term(3, "tag:none".into());
    editor.invoke_remove(2);
    s.shot(&editor, "task-view");
    editor.set_name("Calls".into());
    editor.invoke_changed_any();
    s.click(&editor, "Save");
    assert_eq!(w.prefs.borrow().saved[0].name, "Calls", "{}", w.status());
    w.set_search("");
    s.click(&w.window, "All Tasks");
    s.click(&w.window, "Calls");
    assert_eq!(d.titles(), ["Call Ann", "Call Bob"]);
    assert_eq!(w.search_text(), "call");
    w.window.hide()?;
    for f in s.gui.frames.all() { f.close(); }
    s.settle();
    let again = host(&s.gui, true).context("no window")?;
    assert!(!Rc::ptr_eq(&again, w));
    assert_eq!(again.prefs.borrow().saved[0].name, "Calls");
    Ok(())
}

#[test]
fn navigation_menus_and_filters() -> Result<()> {
    let d = Desk::new(&["Work"], |d| {
        let make = |t: &str, project| task(&d.lists[0], t, TaskEdit {
            planned: Some(Some(day(0))), start: Some(Some(TaskDate::Day(day(-1)))), notes: Some("Call first".into()), priority: Some(2),
            deadline: Some(Some(TaskDate::Day(day(-1)))), categories: Some(vec!["Phone".into(), "Work".into()]), ..Default::default()
        }, Workflow { project, flagged: project, repeat_days: 7 * u16::from(!project), ..Default::default() });
        vec![make("Renewal", true), make("Estimate", false)]
    })?;
    let (s, w) = (&d.s, &d.w);
    s.shot(&w.window, "rich");
    let nav = w.window.global::<TaskNav>();
    let row = |text: &str| nav.get_rows().iter().position(|r| r.text == text && !r.target.starts_with("scope:tag:")).unwrap_or_else(|| panic!("no {text}"));
    let rows = || ElementHandle::find_by_element_type_name(&w.window, "NavLine");
    let menu = |text: &str| {
        rows().nth(row(text)).unwrap().mock_single_click(PointerEventButton::Right);
        s.settle();
        nav.get_menu().iter().map(String::from).collect::<Vec<_>>()
    };
    // Keep the storage row in the visible part of the sidebar for the right click.
    s.click(&w.window, "Collapse Tags");
    s.click(&w.window, "Expand Storage Locations");
    assert_eq!(menu("Work"), ["New Task…", "Exclude from All Tasks", "Exclude from Today", "New Task List…", "Manage Lists…"]);
    s.click(&w.window, "Exclude from Today");
    s.click(&w.window, "Today");
    assert!(d.titles().is_empty());
    assert_eq!(menu("Work")[2], "Include in Today");
    s.click(&w.window, "Include in Today");
    assert_eq!(d.titles().len(), 2);
    s.shot(&w.window, "rich-today");
    // A project stays accessible with storage hidden.
    s.click(&w.window, "Collapse Storage Locations");
    s.click(&w.window, "Projects");
    assert!(menu("Renewal").iter().any(|m| m == "Pause Project"));
    s.shot(&w.window, "nav-menu");
    s.click(&w.window, "Rename Project");
    assert!(w.inline_edit.get(), "{}", w.status());
    d.outline().set_edit_text("Renewed".into());
    d.outline().invoke_edited("Renewed".into());
    d.outline().invoke_edit_save();
    d.settle();
    assert!(nav.get_rows().iter().any(|r| r.text == "Renewed"), "{}", w.status());
    #[cfg(feature = "calendar")]
    for label in ["Manage Lists…", "New Task List"] {
        let before = s.gui.frames.all().len();
        s.click(&w.window, label);
        s.wait(|| s.gui.frames.all().len() > before);
        s.gui.frames.all().last().unwrap().close();
        s.settle();
    }
    s.click(&w.window, "Filters");
    s.shot(&w.window, "filters");
    s.key(&w.window, Key::Escape, &[]);
    w.window.global::<TaskSearch>().invoke_add_filter(2, "Two words".into(), true);
    s.settle();
    assert_eq!(w.search_text(), "-tag:\"Two words\"");
    Ok(())
}

#[test]
fn today_keeps_done_tasks_until_cleanup() -> Result<()> {
    let d = Desk::new(&["Work"], |d| ["A", "B", "C"].iter().enumerate().map(|(n, t)| task(&d.lists[0], t,
        TaskEdit { planned: Some(Some(day(0))), order: Some(n as i64 * 1024), ..Default::default() }, Workflow::default())).collect())?;
    let (s, w) = (&d.s, &d.w);
    d.view("Today");
    d.pick("B");
    d.key(" ", &[]);
    assert!(d.item("B").finished(), "{}", w.status());
    assert_eq!((d.titles().len(), d.chosen()), (3, vec!["C".into()]), "{}", w.status());
    assert!(d.outline().get_rows().iter().any(|r| r.title == "B" && r.done));
    s.shot(&w.window, "today");
    assert_eq!(d.outline().get_completion_key_target(), "Complete Selected");
    d.select(&["B"]);
    assert_eq!(d.outline().get_completion_key_target(), "Reopen Selected");
    d.select(&["B", "C"]);
    assert_eq!(d.outline().get_completion_key_target(), "Complete Selected");
    d.pick("C");
    w.reload();
    assert_eq!(d.titles().len(), 3);
    w.act("hide-done");
    assert_eq!(d.titles(), ["A", "C"]);
    w.undo();
    d.settle();
    assert_eq!((d.titles().len(), d.chosen()), (3, vec!["B".into()]));
    Ok(())
}

#[test]
fn narrow_planner_with_multiple_lists() -> Result<()> {
    let d = Desk::new(&["Studio", "Home"], |d| (0..24).map(|i| {
        task(&d.lists[i % 2], &format!("Prepare the presentation for the quarterly planning meeting {i}"), TaskEdit {
            categories: Some(vec!["Finance".into(), "Follow up with the team".into()]),
            planned: Some(Some(day(1))),
            ..Default::default()
        }, Workflow { project: i < 2, review: Some(day(0).to_string()), ..Default::default() })
    }).collect())?;
    let (s, w) = (&d.s, &d.w);
    w.window.window().set_size(LogicalSize::new(520., 540.));
    s.wait(|| w.narrow.get());
    w.back();
    let shell = w.window.global::<TaskShell>();
    assert!(!shell.get_show_side());
    w.act("toggle-nav");
    assert!(shell.get_show_side());
    w.act("toggle-nav");
    for view in ["Tags", "Upcoming", "Review"] {
        d.view(view);
        s.shot(&w.window, &format!("narrow-{}", view.to_lowercase()));
        assert!(w.window.global::<TaskShell>().get_show_center());
    }
    Ok(())
}

#[test]
fn narrow_window_shows_one_page() -> Result<()> {
    let d = Desk::new(&["Work"], |d| vec![TaskAction::Create(d.lists[0].task_list_id(), named("A"), Workflow::default())])?;
    let (s, w) = (&d.s, &d.w);
    let shell = w.window.global::<TaskShell>();
    d.pick("A");
    w.window.window().set_size(LogicalSize::new(760., 560.));
    s.settle();
    s.wait(|| w.narrow.get());
    assert!(shell.get_show_center() && !shell.get_show_details());
    w.show_details();
    assert!(!shell.get_show_center());
    s.shot(&w.window, "narrow-details");
    w.back();
    assert!(shell.get_show_center());
    assert_eq!(d.chosen(), ["A"]);
    s.shot(&w.window, "narrow");
    Ok(())
}

#[cfg(feature = "calendar")]
#[test]
fn calendar_sync_refreshes_tasks_once() -> Result<()> {
    use thurn_app::Ui;
    let d = Desk::new(&["Work"], |d| vec![task(&d.lists[0], "One", TaskEdit::default(), Workflow::default())])?;
    d.settle();
    let before = d.w.refresh_generation.get();
    d.s.gui.calendar_synced("Up to date", vec![]);
    assert_eq!(d.w.refresh_generation.get(), before + 1);
    d.settle();
    assert!(d.titles().contains(&"One".to_string()));
    Ok(())
}

#[test]
fn delegate_from_mail_and_track_follow_up_across_lists() -> Result<()> {
    let d = Desk::new(&["Work", "Personal"], |d| {
        let row = d.s.db.list(&[d.s.first]).unwrap().remove(0);
        let source = cal::MailSource::capture(&d.s.db, &row).unwrap();
        vec![
            task(&d.lists[0], "Review report", TaskEdit::default(), Workflow {
                inbox: true, source: Some(source), ..Default::default()
            }),
            task(&d.lists[1], "Confirm dates", TaskEdit::default(), Workflow {
                assignment: cal::Assignment::Waiting("Sam Ortiz".into()), ..Default::default()
            }),
        ]
    })?;
    let (s, w, e) = (&d.s, &d.w, d.editor());
    d.view("Inbox");
    d.select(&["Review report"]);
    let sender = e.get_form().sender;
    assert_eq!(sender, "Ann Example <ann@example.org>");
    e.invoke_choose("Owner".into(), 1);
    assert!(!e.get_form().can_save);
    e.invoke_organize();
    assert!(w.status().contains("Enter a name"), "{}", w.status());
    assert!(d.item("Review report").workflow.assignment.is_mine());
    s.click(&w.window, "Use Sender");
    assert_eq!(e.get_person(), sender);
    assert!(e.get_form().can_save && !w.status().contains("Enter a name"));
    s.shot(&w.window, "tasks-delegate");
    s.click(&w.window, "Mark Organized");
    d.settle();
    let saved = d.item("Review report");
    assert_eq!(saved.workflow.assignment, cal::Assignment::Delegated(sender.to_string()));
    assert!(saved.workflow.source.is_some() && !saved.workflow.inbox && saved.task.description.is_empty());
    d.view("Available");
    assert!(d.titles().is_empty());
    d.view("Waiting For");
    assert_eq!(d.titles().len(), 2);
    d.select(&["Review report"]);
    s.shot(&w.window, "tasks-waiting");
    for (query, expected) in [("person:ann is:delegated", "Review report"), ("is:waiting", "Confirm dates"), ("ortiz", "Confirm dates")] {
        w.set_search(query);
        s.settle();
        assert_eq!(d.titles(), [expected]);
    }
    w.set_search("");
    s.settle();
    d.select(&["Review report"]);
    e.invoke_choose("Owner".into(), 0);
    e.invoke_cancel();
    assert_eq!(d.item("Review report").workflow.assignment, saved.workflow.assignment);
    d.select(&["Review report"]);
    e.invoke_choose("Owner".into(), 0);
    e.invoke_save();
    d.settle();
    assert_eq!(d.titles(), ["Confirm dates"]);
    d.view("Available");
    assert_eq!(d.titles(), ["Review report"]);
    w.undo();
    d.settle();
    assert_eq!(d.item("Review report").workflow.assignment, saved.workflow.assignment);
    d.store(&[TaskAction::Change(Box::new(saved), TaskChange::SetDone(true))])?;
    d.view("Waiting For");
    assert_eq!(d.titles(), ["Confirm dates"]);
    Ok(())
}

#[test]
fn waiting_contact_completion_and_free_text() -> Result<()> {
    let d = Desk::new(&["Work"], |d| vec![
        task(&d.lists[0], "Estimate", TaskEdit::default(), Workflow::default()),
    ])?;
    let (s, w, e) = (&d.s, &d.w, d.editor());
    let sent = s.db.upsert_folder("first", "Sent", None, Some("sent"), true)?;
    let raw = b"To: Alice <alice@example.org>, Bob <bob@example.org>\r\n\r\n";
    s.db.insert_headers(sent, &[thurn_store::store::parse_header(1, raw, Some(100), 200, 0)])?;
    let ready = s.gui.contacts.reload(&s.gui.paths);
    s.wait(|| ready.try_recv().is_ok());
    d.view("All Tasks");
    d.select(&["Estimate"]);
    e.invoke_choose("Owner".into(), 2);
    e.invoke_person_edited("bo".into(), true);
    s.click(&w.window, "Waiting for");
    for key in ["a", "l"] { s.key(&w.window, key, &[]); }
    assert_eq!(e.get_person(), "al");
    s.wait(|| e.get_form().people.row_count() > 0);
    assert_eq!(e.get_form().people.row_data(0).unwrap(), "Alice <alice@example.org>");
    s.shot(&w.window, "tasks-contact");
    s.click(&w.window, "Alice <alice@example.org>");
    assert_eq!(e.get_form().people.row_count(), 0);
    e.invoke_save();
    d.settle();
    assert_eq!(d.item("Estimate").workflow.assignment, cal::Assignment::Waiting("Alice <alice@example.org>".into()));
    d.select(&["Estimate"]);
    e.invoke_person_edited("  Taylor  ".into(), true);
    e.invoke_save();
    d.settle();
    assert_eq!(d.item("Estimate").workflow.assignment.person(), Some("Taylor"));
    Ok(())
}

#[test]
fn follow_up_capture_keeps_last_contact_above_the_footer() -> Result<()> {
    let d = Desk::new(&["Work"], |_| vec![])?;
    let (s, w) = (&d.s, &d.w);
    let sent = s.db.upsert_folder("first", "Sent", None, Some("sent"), true)?;
    let raw = b"To: Alex <alex@example.org>, Alexia <alexia@example.org>, Alice <alice@example.org>\r\n\r\n";
    s.db.insert_headers(sent, &[thurn_store::store::parse_header(1, raw, Some(100), 200, 0)])?;
    let ready = s.gui.contacts.reload(&s.gui.paths);
    s.wait(|| ready.try_recv().is_ok());

    s.click(&w.window, "Waiting For");
    assert!(d.outline().get_waiting_clear());
    s.shot(&w.window, "tasks-waiting-clear");
    d.key("n", &[Key::Control]);
    assert!(w.quick.borrow().is_some());
    s.click(&s.window::<CaptureWindow>(), "Cancel");
    s.click(&w.window, "New Follow-Up…");
    let q = s.window::<CaptureWindow>();
    let capture = q.global::<TaskEditor>();
    assert_eq!(capture.get_form().owner, 2);
    q.window().set_size(LogicalSize::new(500., 445.));
    s.settle();
    s.click(&q, "Waiting for");
    for key in ["a", "l"] { s.key(&q, key, &[]); }
    s.wait(|| capture.get_form().people.row_count() == 3);
    let last = capture.get_form().people.row_data(2).unwrap();
    // Lay out the suggestions and scroll them into view even when PNG output is off.
    q.window().take_snapshot()?;
    s.shot(&q, "tasks-follow-up");
    s.click(&q, &last);
    assert_eq!(capture.get_person(), last);
    s.click(&q, "Cancel");
    assert!(d.titles().is_empty());
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn command_shortcuts_with_only_appkit_modifier_flags() -> Result<()> {
    use slint::winit_030::winit::{event::WindowEvent as NativeEvent, keyboard::ModifiersState};

    let d = Desk::new(&["Work"], |_| vec![])?;
    let w = &d.w;
    let frame = w.frame.borrow().as_ref().unwrap().clone();
    let flags = |state: ModifiersState| frame.activation_event(&NativeEvent::ModifiersChanged(state.into()));
    let release = || {
        // The test backend has no winit handler to release modifiers after the filter.
        w.window.window().dispatch_event(WindowEvent::KeyReleased { text: Key::Control.into() });
    };
    d.s.click(&w.window, "Waiting For");
    flags(ModifiersState::CONTROL);
    d.key("n", &[]);
    assert!(w.quick.borrow().is_none());

    flags(ModifiersState::SUPER);
    d.key("f", &[]);
    release();
    assert!(w.window.get_search_focus());
    w.window.invoke_focus_outline();
    d.s.settle();
    flags(ModifiersState::SUPER);
    d.key("n", &[]);
    release();
    assert!(w.quick.borrow().is_some());
    d.s.click(&d.s.window::<CaptureWindow>(), "Cancel");
    d.key("n", &[]);
    assert!(w.quick.borrow().is_none());
    Ok(())
}

#[test]
fn projects_show_next_work_and_deadlines_even_when_collapsed() -> Result<()> {
    let d = Desk::new(&["Work", "Home"], |d| {
        let project = |list: usize, name: &str, sequential| task(&d.lists[list], name,
            TaskEdit::default(), Workflow { project: true, sequential, ..Default::default() });
        vec![project(0, "Product launch", false), project(1, "Kitchen remodel", true), project(0, "Planning", false)]
    })?;
    let (s, w) = (&d.s, &d.w);
    let add = |list: usize, parent: &str, title: &str, order: i64, due: Option<i64>, assignment| {
        task(&d.lists[list], title, TaskEdit {
            order: Some(order), deadline: due.map(|n| Some(TaskDate::Day(day(n)))),
            ..child(&d.item(parent).task.binding)
        }, Workflow { assignment, ..Default::default() })
    };
    use cal::Assignment::{Mine, Delegated, Waiting};
    d.store(&[
        add(0, "Product launch", "Choose a venue", 1, Some(-4), Mine),
        add(0, "Product launch", "Confirm guest list", 2, Some(1), Delegated("Alex".into())),
        add(0, "Product launch", "Draft the announcement", 3, Some(5), Mine),
        add(1, "Kitchen remodel", "Get a quote", 1, None, Waiting("Sam".into())),
        add(1, "Kitchen remodel", "Order cabinets", 2, Some(-1), Mine),
    ])?;
    d.store(&[TaskAction::Change(Box::new(d.item("Choose a venue")), TaskChange::SetDone(true))])?;
    d.view("Projects");
    let row = |name| d.outline().get_rows().row_data(d.row(name)).unwrap();
    let launch = row("Product launch");
    assert_eq!(launch.progress, "2 left");
    assert_eq!(launch.next_action, "Next · Draft the announcement");
    assert_eq!(launch.task_due.text, "Task due Tomorrow");
    assert!(launch.task_due.tip.contains("Confirm guest list"));
    assert!(row("Kitchen remodel").next_action.is_empty());
    assert!(row("Kitchen remodel").info.contains("Waiting for Sam"));
    assert_eq!(row("Kitchen remodel").task_due.tone, MarkTone::Late);
    assert_eq!(row("Planning").next_action, "Add first task…");
    s.shot(&w.window, "projects-expanded");
    s.click(&w.window, "Collapse All");
    assert_eq!(d.titles().len(), 3);
    assert_eq!(w.status(), "3 projects");
    s.shot(&w.window, "projects-overview");
    s.click(&w.window, "Next · Draft the announcement");
    assert_eq!(d.chosen(), ["Draft the announcement"]);
    assert_eq!(w.prefs.borrow().view, "Projects");
    assert!(row("Kitchen remodel").collapsed);
    s.shot(&w.window, "projects-next");
    s.click(&w.window, "Collapse All");
    assert_eq!(d.chosen(), ["Product launch"]);
    s.click(&w.window, "Task due Tomorrow");
    assert_eq!(d.chosen(), ["Confirm guest list"]);
    s.click(&w.window, "Collapse All");
    s.click(&w.window, "Expand All");
    assert_eq!(d.titles().len(), 8);
    s.click(&w.window, "Add first task…");
    assert!(w.entry.borrow().is_some());
    d.write("Set a budget", false);
    assert_eq!(w.status(), "Saved");
    assert_eq!(d.parent("Set a budget").as_deref(), Some("Planning"));
    assert_eq!(row("Planning").next_action, "Next · Set a budget");
    w.set_search("budget");
    s.settle();
    assert!(row("Planning").next_action.is_empty());
    assert!(!d.planner().get_can_fold_projects());
    w.set_search("");
    s.settle();
    w.window.window().set_size(LogicalSize::new(650., 520.));
    s.wait(|| w.narrow.get());
    w.back();
    s.shot(&w.window, "projects-narrow");
    Ok(())
}

#[test]
fn empty_projects_opens_project_capture() -> Result<()> {
    let d = Desk::new(&["Work"], |_| vec![])?;
    d.view("Projects");
    assert!(d.outline().get_projects_clear());
    d.s.shot(&d.w.window, "projects-empty");
    d.s.click(&d.w.window, "New Project…");
    let capture = d.s.window::<CaptureWindow>();
    assert_eq!(capture.get_heading(), "New Project");
    d.s.click(&capture, "Cancel");
    assert!(d.titles().is_empty());
    Ok(())
}
