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
    s.click(&w.window, "Flag");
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
    drag.set_pointer_x(400.);
    drag.set_pointer_y(655.);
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
    let row = |text: &str| nav.get_rows().iter().position(|r| r.text == text).unwrap_or_else(|| panic!("no {text}"));
    let rows = || ElementHandle::find_by_element_type_name(&w.window, "NavLine");
    let menu = |text: &str| {
        rows().nth(row(text)).unwrap().mock_single_click(PointerEventButton::Right);
        s.settle();
        nav.get_menu().iter().map(String::from).collect::<Vec<_>>()
    };
    assert_eq!(menu("Work"), ["New Task…", "Exclude from All Tasks", "Exclude from Today", "New Task List…", "Manage Lists…"]);
    s.click(&w.window, "Exclude from Today");
    s.click(&w.window, "Today");
    assert!(d.titles().is_empty());
    assert_eq!(menu("Work")[2], "Include in Today");
    s.click(&w.window, "Include in Today");
    assert_eq!(d.titles().len(), 2);
    s.shot(&w.window, "rich-today");
    // A project opens under its list and keeps its commands.
    let list = d.lists[0].task_list_id().id.to_string();
    d.view(&list);
    s.click(&w.window, "Expand");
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
