use super::*;
use crate::{
    live::tests::{test_mailboxes, wait},
    local_pim_test::find,
};

#[test]
#[ignore = "requires isolated GTK"]
fn task_window_workflow() -> Result<()> {
    let (_app, g, db, folder, _) = test_mailboxes()?;
    let acct = g.cfg().pim_account(thurn_core::config::LOCAL_PIM)?;
    thurn_core::send::block_on(cal::create_collection(
        &acct,
        &g.paths,
        cal::CollectionKind::Tasks,
        None,
        "Work",
        "",
    ))?;
    let w = g.tasks_window();
    wait(|| w.window.is_mapped());
    assert!(g.windows.calendar.borrow().is_none());
    assert!(Rc::ptr_eq(&w, &g.tasks_window()));
    let save = |title: &str, count| {
        let entry = find(w.form.upcast_ref(), &|e: &gtk::Entry| {
            e.placeholder_text().as_deref() == Some("What needs doing?")
        })
        .unwrap();
        entry.set_text(title);
        w.save.emit_clicked();
        wait(|| !w.busy.get());
        assert_eq!(w.model().items.len(), count, "{}", w.status.text());
        assert!(!w.dirty.get(), "{}", w.status.text());
    };
    w.capture(true, None, None);
    let long_title = "Trip ".repeat(30);
    save(long_title.trim(), 1);
    assert_eq!(w.selected(), [0]);
    let keys = w
        .window
        .observe_controllers()
        .iter::<glib::Object>()
        .flatten()
        .find_map(|o| o.downcast::<gtk::EventControllerKey>().ok())
        .unwrap();
    let press = |key: gdk::Key, mods: gdk::ModifierType| {
        assert!(
            keys.emit_by_name::<bool>("key-pressed", &[&key, &0u32, &mods]),
            "{key:?}"
        );
        wait(|| !w.busy.get());
    };
    press(gdk::Key::Insert, gdk::ModifierType::empty());
    save("Pack", 2);
    assert_eq!(w.model().context[1].parent, Some(0));
    press(gdk::Key::Left, gdk::ModifierType::ALT_MASK);
    assert!(
        w.model().context.iter().all(|ctx| ctx.parent.is_none()),
        "{}",
        w.status.text()
    );
    press(gdk::Key::z, gdk::ModifierType::CONTROL_MASK);
    assert_eq!(w.model().context[1].parent, Some(0));
    press(gdk::Key::F2, gdk::ModifierType::empty());
    let inline = find(w.list.upcast_ref(), &|_: &gtk::Entry| true).unwrap();
    inline.set_text("Pack bags");
    w.reload();
    assert!(inline.is_ancestor(&w.list));
    assert_eq!(inline.text(), "Pack bags");
    press(gdk::Key::s, gdk::ModifierType::CONTROL_MASK);
    assert_eq!(w.model().items[1].task.summary, "Pack bags");
    press(gdk::Key::z, gdk::ModifierType::CONTROL_MASK);
    assert_eq!(w.model().items[1].task.summary, "Pack");
    w.list.row_at_index(1).unwrap().grab_focus();
    press(gdk::Key::Return, gdk::ModifierType::CONTROL_MASK);
    assert!(w.model().items[1].task.done);
    press(gdk::Key::Return, gdk::ModifierType::CONTROL_MASK);
    assert!(!w.model().items[1].task.done);
    let toggle = |name: &str| {
        find(w.list.upcast_ref(), &|b: &gtk::Button| {
            b.tooltip_text().as_deref() == Some(name)
        })
        .unwrap()
        .emit_clicked();
    };
    toggle("Collapse subtasks");
    assert_eq!(w.selected(), [0]);
    assert_eq!(*w.visible.borrow(), [Some(0)]);
    w.search.set_text("pack");
    w.draw();
    assert_eq!(*w.visible.borrow(), [Some(0), Some(1)]);
    assert!(!w.manual());
    w.search.set_text("");
    w.draw();
    toggle("Expand subtasks");
    w.complete(&[0], true, false);
    wait(|| !w.busy.get());
    assert!(w.model().items[0].finished());
    assert!(w.model().context[1].available);
    w.undo();
    wait(|| !w.busy.get());
    assert!(!w.model().items[0].finished(), "{}", w.status.text());
    w.list.select_all();
    assert_eq!(w.selected().len(), 2);
    let tags = find(w.form.upcast_ref(), &|e: &gtk::Entry| {
        e.placeholder_text().as_deref() == Some("Comma separated")
    })
    .unwrap();
    tags.set_text("travel, plans");
    w.save.emit_clicked();
    wait(|| !w.busy.get());
    assert!(w.model().items.iter().all(|r| r.task.categories == ["travel", "plans"]));
    assert_eq!(w.model().items[1].task.summary, "Pack");
    assert!(w.model().items[0].workflow.project);
    w.undo();
    wait(|| !w.busy.get());
    assert!(w.model().items.iter().all(|r| r.task.categories.is_empty()));
    w.list.unselect_all();
    w.list.select_row(w.list.row_at_index(1).as_ref());
    let title = w.editing.borrow().as_ref().unwrap().title().unwrap();
    title.grab_focus();
    title.select_region(0, 3);
    let focus = gtk::prelude::GtkWindowExt::focus(&w.window);
    g.refresh_tasks();
    assert!(w.refresh_deferred.get());
    assert_eq!(focus, gtk::prelude::GtkWindowExt::focus(&w.window));
    assert_eq!(title.selection_bounds(), Some((0, 3)));
    assert_eq!(w.editing.borrow().as_ref().unwrap().title().unwrap(), title);
    title.set_text("Unsaved notes");
    w.reload();
    assert_eq!(
        w.editing.borrow().as_ref().unwrap().title().unwrap().text(),
        "Unsaved notes"
    );
    assert!(w.prevent_quit());
    w.cancel();
    let cal = g.calendar_window();
    cal.show_tasks(false);
    wait(|| cal.window.is_mapped());
    let open = find(cal.window.upcast_ref(), &|b: &gtk::Button| {
        b.tooltip_text().as_deref() == Some("Open in Tasks")
    })
    .unwrap();
    open.emit_clicked();
    assert_eq!(w.selected(), [0]);
    cal.window.close();
    wait(|| !cal.window.is_visible());
    assert!(w.window.is_visible());
    let row = w.nav.row_at_index(5).unwrap();
    w.nav.emit_by_name::<()>("row-activated", &[&row]);
    assert_eq!(*w.visible.borrow(), [Some(0), Some(1)]);
    g.task_from_message(&db.list(&[folder])?[0]);
    save("Reply", 3);
    assert!(w.model().items.iter().any(|r| r.workflow.source.is_some()));
    w.window.set_default_size(760, 560);
    wait(|| w.narrow.get());
    w.show_details();
    assert!(!w.center.get_visible());
    let selected = w.selected_ids();
    w.back();
    assert!(w.center.get_visible());
    assert_eq!(selected, w.selected_ids());
    let project = w.model().items.iter().find(|r| r.workflow.project).unwrap().id();
    w.prefs
        .borrow_mut()
        .saved
        .push(("Packing".into(), "All Tasks".into(), "pack".into(), 1).into());
    w.prefs.borrow_mut().collapsed.insert(project.clone());
    w.window.close();
    wait(|| g.windows.tasks.borrow().is_none());
    assert!(db.state("", PREFS)?.is_some());
    let again = g.tasks_window();
    assert!(again.prefs.borrow().collapsed.contains(&project));
    let row = again.nav.row_at_index((VIEWS.len() + 1) as i32).unwrap();
    again.nav.emit_by_name::<()>("row-activated", &[&row]);
    assert_eq!(again.search.text(), "pack");
    assert_eq!(again.sort.selected(), 1);
    assert_eq!(again.visible.borrow().len(), 2);
    again.window.close();
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn refresh_preserves_anchor_focus_and_multiselection() -> Result<()> {
    let (_app, g, ..) = test_mailboxes()?;
    let cfg = g.cfg();
    let acct = cfg.pim_account(thurn_core::config::LOCAL_PIM)?;
    thurn_core::send::block_on(cal::create_collection(
        &acct,
        &g.paths,
        cal::CollectionKind::Tasks,
        None,
        "Work",
        "",
    ))?;
    let lists = cal::calendars(&g.store)?;
    let list = lists
        .iter()
        .find(|c| c.is_local() && c.has_tasks())
        .unwrap()
        .task_list_id();
    let create = |title: String| {
        TaskAction::Create(
            list,
            TaskEdit {
                title: Some(title),
                ..Default::default()
            },
            cal::Workflow::default(),
        )
    };
    let many: Vec<_> = (0..200).map(|i| create(format!("Task {i:03}"))).collect();
    cal::save_tasks(&g.paths, &cfg, &many)?;
    let w = g.tasks_window();
    let adj = w.scroll.vadjustment();
    wait(|| w.window.is_mapped() && adj.page_size() > 0. && adj.upper() > 5000.);
    let row = |i| w.list.row_at_index(i).unwrap();
    let y = |i| f64::from(row(i).compute_bounds(&w.list).unwrap().y());
    w.list.unselect_all();
    row(103).grab_focus();
    w.list.select_row(Some(&row(103)));
    w.list.select_row(Some(&row(105)));
    let ids = w.selected_ids();
    assert_eq!(ids.len(), 2);
    adj.set_value(y(100) + 6.);
    cal::save_tasks(&g.paths, &cfg, &[create("Ahead".into())])?;
    w.reload();
    wait(|| row(101).height() > 0 && (adj.value() - y(101) - 6.).abs() < 1.);
    assert_eq!(w.selected_ids(), ids);
    assert!(row(104).has_focus());
    let check = find(row(104).upcast_ref(), &|_: &gtk::CheckButton| true).unwrap();
    check.grab_focus();
    w.reload();
    let check = find(row(104).upcast_ref(), &|_: &gtk::CheckButton| true).unwrap();
    assert!(check.has_focus());
    assert_eq!(w.selected_ids(), ids);
    w.window.close();
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn hierarchy_repairs_and_drop_targets() -> Result<()> {
    let (_app, g, db, ..) = test_mailboxes()?;
    let acct = g.cfg().pim_account(thurn_core::config::LOCAL_PIM)?;
    thurn_core::send::block_on(cal::create_collection(
        &acct,
        &g.paths,
        cal::CollectionKind::Tasks,
        None,
        "Work",
        "",
    ))?;
    let c = cal::calendars(&db)?
        .into_iter()
        .find(|c| c.is_local() && c.has_tasks())
        .unwrap();
    for (id, extra) in [("A", "RELATED-TO:gone\n"), ("B", ""), ("C", "")] {
        let raw = format!(
            "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VTODO\nUID:{id}\nSUMMARY:{id}\n{extra}END:VTODO\nEND:VCALENDAR"
        );
        db.put_event(c.id, &format!("local:{id}"), "original", &raw)?;
    }
    let w = g.tasks_window();
    let row = |i| w.list.row_at_index(i).unwrap();
    wait(|| w.window.is_mapped() && row(0).height() > 0);
    w.list.unselect_all();
    w.list.select_row(Some(&row(0)));
    assert!(w.model().context[0].unresolved);
    let parent = find(w.form.upcast_ref(), &|dd: &gtk::DropDown| {
        dd.model()
            .and_then(|m| m.item(0))
            .and_downcast::<gtk::StringObject>()
            .is_some_and(|s| s.string() == "No parent")
    })
    .unwrap();
    assert_eq!(
        parent
            .selected_item()
            .and_downcast::<gtk::StringObject>()
            .unwrap()
            .string(),
        "Keep unresolved parent"
    );
    parent.set_selected(0);
    w.save.emit_clicked();
    wait(|| !w.busy.get() && row(0).height() > 0);
    assert!(!w.model().context[0].unresolved);
    let drop_on = |src: i32, dest: i32, fraction: f64| {
        let from = row(src);
        w.list.unselect_all();
        w.list.select_row(Some(&from));
        let to = row(dest);
        let drop = to
            .observe_controllers()
            .iter::<glib::Object>()
            .flatten()
            .find_map(|o| o.downcast::<gtk::DropTarget>().ok())
            .unwrap();
        let data = glib::value::BoxedValue(from.to_value());
        let y = f64::from(to.height()) * fraction;
        let accepted = drop.emit_by_name::<bool>("drop", &[&data, &0f64, &y]);
        wait(|| !w.busy.get() && row(0).height() > 0);
        accepted
    };
    assert!(drop_on(2, 0, 0.5));
    assert_eq!(w.model().items[1].task.summary, "C");
    assert_eq!(w.model().context[1].parent, Some(0));
    assert!(!drop_on(0, 1, 0.5), "must not allow a cycle");
    assert!(drop_on(1, 2, 0.9));
    assert!(w.model().context.iter().all(|c| c.parent.is_none()));
    assert_eq!(w.model().items[2].task.summary, "C");
    assert!(drop_on(2, 0, 0.1));
    assert_eq!(w.model().items[0].task.summary, "C");
    w.window.close();
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn task_organizing_and_quick_entry() -> Result<()> {
    let (_app, g, db, folder, _) = test_mailboxes()?;
    let cfg = g.cfg();
    let acct = cfg.pim_account(thurn_core::config::LOCAL_PIM)?;
    thurn_core::send::block_on(cal::create_collection(
        &acct,
        &g.paths,
        cal::CollectionKind::Tasks,
        None,
        "Development",
        "",
    ))?;
    let list = cal::calendars(&db)?
        .into_iter()
        .find(|c| c.has_tasks())
        .unwrap()
        .task_list_id();
    let create = |name: &str, project: bool, parent: Option<cal::TaskBinding>, day: i64| {
        TaskAction::Create(
            list,
            TaskEdit {
                title: Some(name.into()),
                parent: parent.map(Some),
                deadline: Some(Some(TaskDate::Day(
                    jiff::Zoned::now().date().checked_add(day.days()).unwrap(),
                ))),
                categories: Some(vec!["release".into(), "windows".into()]),
                ..Default::default()
            },
            cal::Workflow {
                project,
                ..Default::default()
            },
        )
    };
    cal::save_tasks(&g.paths, &cfg, &[create("Windows release", true, None, 5)])?;
    let w = g.tasks_window();
    let parent = w.model().items[0].task.binding.clone();
    let project = w.model().items[0].id();
    cal::save_tasks(
        &g.paths,
        &cfg,
        &[
            create("Prepare release package", false, Some(parent.clone()), 1),
            create("Verify installer signature", false, Some(parent), 0),
            create("Update download page", false, None, -1),
        ],
    )?;
    w.reload();
    wait(|| w.window.is_mapped() && w.list.row_at_index(1).unwrap().height() > 0);
    let row = |n| w.list.row_at_index(n).unwrap();
    let click = |at: &gtk::Widget, tip: &str| {
        find(at, &|b: &gtk::Button| b.tooltip_text().as_deref() == Some(tip))
            .unwrap()
            .emit_clicked();
    };
    let clicked = row(1);
    let context = clicked
        .observe_controllers()
        .iter::<glib::Object>()
        .flatten()
        .filter_map(|o| o.downcast::<gtk::GestureClick>().ok())
        .find(|g| g.button() == 3)
        .unwrap();
    context.emit_by_name::<()>("pressed", &[&1i32, &14f64, &12f64]);
    let menu = crate::local_pim_test::wait_for_popup(clicked.upcast_ref());
    assert!(find(menu.upcast_ref(), &|l: &gtk::Label| l.text() == "Add Subtask").is_some());
    assert_eq!(w.selected(), [1]);
    menu.popdown();
    wait(|| menu.parent().is_none());
    click(row(1).upcast_ref(), "Flag on this device");
    wait(|| !w.busy.get());
    assert!(w.model().items[1].workflow.flagged, "{}", w.status.text());
    assert_eq!(w.model().items[1].task.priority, 0);
    let flagged = w.model().items[1].id();
    w.reload();
    assert!(w.model().items.iter().any(|r| r.id() == flagged && r.workflow.flagged));
    click(row(1).upcast_ref(), "Filter by release");
    assert_eq!(w.search.text(), "tag:release");
    w.search.set_text("");
    let list_row = w.nav.row_at_index(VIEWS.len() as i32 + 1).unwrap();
    click(list_row.upcast_ref(), "Expand");
    let project_row = w.nav.row_at_index(VIEWS.len() as i32 + 2).unwrap();
    w.nav.emit_by_name::<()>("row-activated", &[&project_row]);
    assert_eq!(w.prefs.borrow().view, format!("project:{project}"));
    assert_eq!(w.visible.borrow().len(), 3);
    let edited = w.model().items[w.visible.borrow()[1].unwrap()].id();
    let date = find(row(1).upcast_ref(), &|b: &gtk::Button| {
        b.label().is_some_and(|t| t.starts_with("Due"))
    })
    .unwrap();
    date.emit_clicked();
    let popup = crate::local_pim_test::wait_for_popup(row(1).upcast_ref());
    find(popup.upcast_ref(), &|b: &gtk::Button| {
        b.label().as_deref() == Some("Clear")
    })
    .unwrap()
    .emit_clicked();
    wait(|| !w.busy.get());
    assert!(
        w.model()
            .items
            .iter()
            .find(|r| r.id() == edited)
            .unwrap()
            .task
            .deadline
            .is_none(),
        "{}",
        w.status.text()
    );
    w.capture(false, None, None);
    let dialog = w.quick.borrow().as_ref().unwrap().clone();
    wait(|| dialog.is_mapped());
    dialog.close();
    assert!(w.quick.borrow().is_none() && !w.dirty.get());
    let source = MailSource::capture(&db, &db.list(&[folder])?[0])?;
    w.capture(
        false,
        None,
        Some(capture::FromMail {
            title: "Review test report".into(),
            link: source,
            selection: Some("Excerpt".into()),
        }),
    );
    let quote = find(w.form.upcast_ref(), &|b: &gtk::CheckButton| {
        b.label().is_some_and(|s| s.contains("selected email"))
    })
    .unwrap();
    assert!(!quote.is_active());
    quote.set_active(true);
    w.save.emit_clicked();
    wait(|| !w.busy.get());
    assert!(w.quick.borrow().is_none(), "{}", w.status.text());
    let m = w.model();
    let r = m.items.iter().find(|r| r.task.summary == "Review test report").unwrap();
    assert_eq!(r.task.description, "Excerpt");
    assert_eq!(
        r.task.parent.as_ref(),
        Some(&m.items.iter().find(|r| r.id() == project).unwrap().task.binding.uid)
    );
    assert!(r.workflow.source.is_some());
    let task_id = r.id();
    let task = || w.model().items.iter().find(|r| r.id() == task_id).unwrap().clone();
    assert_eq!(w.selected_ids(), std::slice::from_ref(&task_id));
    let priority = find(w.form.upcast_ref(), &|d: &gtk::DropDown| {
        d.model()
            .and_then(|m| m.item(1))
            .and_downcast::<gtk::StringObject>()
            .is_some_and(|s| s.string().contains("Highest"))
    })
    .unwrap();
    priority.set_selected(1);
    wait(|| !w.busy.get());
    assert_eq!(task().task.priority, 1, "{}", w.status.text());
    let tags = find(w.form.upcast_ref(), &|e: &gtk::Entry| {
        e.placeholder_text().as_deref() == Some("Comma separated")
    })
    .unwrap();
    tags.set_text("rel");
    find(w.form.upcast_ref(), &|b: &gtk::Button| {
        b.label().as_deref() == Some("+ release")
    })
    .unwrap()
    .emit_clicked();
    assert!(tags.text().is_empty());
    w.save.emit_clicked();
    wait(|| !w.busy.get());
    assert_eq!(task().task.categories, ["release"]);
    click(w.form.upcast_ref(), "Remove release");
    w.save.emit_clicked();
    wait(|| !w.busy.get());
    assert!(task().task.categories.is_empty());
    let today = w.nav.row_at_index(1).unwrap();
    let drop = today
        .observe_controllers()
        .iter::<glib::Object>()
        .flatten()
        .find_map(|o| o.downcast::<gtk::DropTarget>().ok())
        .unwrap();
    let data = glib::value::BoxedValue(w.list.selected_rows()[0].to_value());
    assert!(drop.emit_by_name::<bool>("drop", &[&data, &0f64, &0f64]));
    wait(|| !w.busy.get());
    assert_eq!(task().planned(), Some(jiff::Zoned::now().date()));
    assert!(task().task.deadline.is_none());
    w.window.close();
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn planning_and_review() -> Result<()> {
    let (_app, g, db, _, _) = test_mailboxes()?;
    let cfg = g.cfg();
    let acct = cfg.pim_account(thurn_core::config::LOCAL_PIM)?;
    thurn_core::send::block_on(cal::create_collection(
        &acct,
        &g.paths,
        cal::CollectionKind::Mixed,
        None,
        "Studio",
        "",
    ))?;
    let c = &cal::calendars(&db)?[0];
    let list = c.task_list_id();
    let today = jiff::Zoned::now().date();
    let tomorrow = today + 1.day();
    let stamp = today.strftime("%Y%m%d");
    let data = format!(
        "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:shared\nSUMMARY:Budget meeting\nDTSTART:{stamp}T100000\nDURATION:PT1H\nRRULE:FREQ=DAILY;COUNT=2\nEND:VEVENT\nEND:VCALENDAR"
    );
    thurn_core::send::block_on(cal::import_ics(&cfg, &g.paths, c, &data))?;
    let project = |name: &str, day: Date| {
        TaskAction::Create(
            list,
            TaskEdit {
                title: Some(name.into()),
                ..Default::default()
            },
            cal::Workflow {
                project: true,
                review: Some(day.to_string()),
                review_days: 3,
                ..Default::default()
            },
        )
    };
    cal::save_tasks(
        &g.paths,
        &cfg,
        &[
            project("Annual report", today - 1.day()),
            project("Product launch", today),
        ],
    )?;
    let parent = cal::task_items(&db, std::slice::from_ref(c))?
        .into_iter()
        .find(|r| r.task.summary == "Annual report")
        .unwrap();
    let make = |name: &str, planned: Option<Date>, deadline: Option<Date>| {
        TaskAction::Create(
            list,
            TaskEdit {
                title: Some(name.into()),
                planned: Some(planned),
                deadline: Some(deadline.map(TaskDate::Day)),
                parent: Some(Some(parent.task.binding.clone())),
                categories: Some(vec!["Design team".into(), "Work".into()]),
                priority: Some(3),
                ..Default::default()
            },
            cal::Workflow {
                flagged: true,
                ..Default::default()
            },
        )
    };
    cal::save_tasks(
        &g.paths,
        &cfg,
        &[
            make("Approve design", None, Some(today)),
            make("Prepare notes", Some(today), None),
            make("Review feedback", None, Some(today - 1.day())),
        ],
    )?;
    let w = g.tasks_window();
    wait(|| w.window.is_mapped());
    let open = |view: &str| {
        let n = w
            .targets
            .borrow()
            .iter()
            .find(|(_, (v, _))| v == view)
            .unwrap()
            .0
            .to_owned();
        let row = w.nav.row_at_index(n).unwrap();
        w.nav.emit_by_name::<()>("row-activated", &[&row]);
    };
    let has = |text: &str| find(w.list.upcast_ref(), &|l: &gtk::Label| l.text() == text).is_some();
    open("Today");
    wait(|| has("Budget meeting"));
    for title in ["Overdue", "Calendar", "Planned", "Due Today"] {
        assert!(has(title), "{title}");
    }
    assert_eq!(w.visible.borrow().iter().flatten().count(), 3);
    find(w.side.upcast_ref(), &|b: &gtk::ToggleButton| {
        b.tooltip_text().as_deref() == Some("Show or hide date filter")
    })
    .unwrap()
    .set_active(true);
    let select = |name: &str| {
        let m = w.model();
        let n = w
            .visible
            .borrow()
            .iter()
            .position(|i| i.is_some_and(|i| m.items[i].task.summary == name))
            .unwrap();
        w.list.select_row(w.list.row_at_index(n as i32).as_ref());
    };
    select("Approve design");
    select("Prepare notes");
    let day = if tomorrow.month() == today.month() {
        tomorrow
    } else {
        today - 1.day()
    };
    let drop_day = || {
        let button = find(w.mini.upcast_ref(), &|b: &gtk::Button| {
            b.tooltip_text()
                .is_some_and(|t| t.starts_with(&day.strftime("%A, %B %-d").to_string()))
        })
        .unwrap();
        let target = button
            .observe_controllers()
            .iter::<glib::Object>()
            .flatten()
            .find_map(|o| o.downcast::<gtk::DropTarget>().ok())
            .unwrap();
        let data = glib::value::BoxedValue(w.list.selected_rows()[0].to_value());
        assert!(target.emit_by_name::<bool>("drop", &[&data, &0f64, &0f64]));
        wait(|| !w.busy.get());
    };
    drop_day();
    assert_eq!(
        w.model().items.iter().filter(|r| r.planned() == Some(day)).count(),
        2,
        "{}",
        w.status.text()
    );
    let approval = || {
        w.model()
            .items
            .iter()
            .find(|r| r.task.summary == "Approve design")
            .unwrap()
            .clone()
    };
    assert_eq!(approval().task.deadline, Some(TaskDate::Day(today)));
    w.undo();
    wait(|| !w.busy.get());
    assert_eq!(approval().planned(), None);
    w.list.unselect_all();
    select("Approve design");
    find(w.mini.upcast_ref(), &|_: &gtk::DropDown| true)
        .unwrap()
        .set_selected(1);
    drop_day();
    assert_eq!(approval().task.deadline, Some(TaskDate::Day(day)));
    assert_eq!(approval().planned(), None);
    open("Upcoming");
    wait(|| has("Budget meeting"));
    assert_eq!(w.nav.selected_row().unwrap().index(), 2);
    w.choose_day(today, false);
    w.choose_day(tomorrow, true);
    assert_eq!(planner::range(&w.prefs.borrow().view), Some((today, tomorrow)));
    wait(|| has("Budget meeting"));
    let events = find(w.planner.upcast_ref(), &|b: &gtk::CheckButton| {
        b.label().as_deref() == Some("Calendar events")
    })
    .unwrap();
    events.set_active(false);
    assert!(!has("Budget meeting"));
    assert!(has("Prepare notes"));
    open("tag:Design team");
    assert_eq!(w.visible.borrow().iter().flatten().count(), 4);
    let filters = find(w.window.upcast_ref(), &|b: &gtk::MenuButton| {
        b.label().as_deref() == Some("Filters")
    })
    .unwrap();
    filters.popup();
    let pop = crate::local_pim_test::wait_for_popup(filters.upcast_ref());
    let body = pop.child().unwrap();
    find(body.upcast_ref(), &|_: &gtk::DropDown| true)
        .unwrap()
        .set_selected(2);
    find(body.upcast_ref(), &|e: &gtk::Entry| {
        e.placeholder_text().as_deref() == Some("Tag name")
    })
    .unwrap()
    .set_text("Design team");
    find(body.upcast_ref(), &|b: &gtk::Button| {
        b.label().as_deref() == Some("Add filter")
    })
    .unwrap()
    .emit_clicked();
    assert_eq!(w.search.text(), r#"tag:"Design team""#);
    let q = r#"tag:"Design team" tag:work project:"Annual report" list:studio is:flagged priority:3 -has:mail -due:none approve"#;
    w.prefs
        .borrow_mut()
        .saved
        .push(("Approvals".into(), "All Tasks".into(), q.into(), 2).into());
    w.navigation();
    let n = *w.targets.borrow().iter().find(|(_, (_, s))| s.is_some()).unwrap().0;
    w.nav
        .emit_by_name::<()>("row-activated", &[&w.nav.row_at_index(n).unwrap()]);
    assert!(has("Approve design") && !has("Prepare notes"));
    assert_eq!(w.sort.selected(), 2);
    open("Review");
    assert!(w.search.text().is_empty());
    assert_eq!(w.visible.borrow().len(), 4);
    assert_eq!(w.reviewing.borrow().as_deref(), Some(parent.id().as_str()));

    find(w.planner.upcast_ref(), &|b: &gtk::Button| {
        b.label().as_deref() == Some("Mark Reviewed")
    })
    .unwrap()
    .emit_clicked();
    wait(|| !w.busy.get());
    let flow = || {
        w.model()
            .items
            .iter()
            .find(|r| r.id() == parent.id())
            .unwrap()
            .workflow
            .clone()
    };
    assert_eq!(flow().last_review, Some(today.to_string()), "{}", w.status.text());
    assert_eq!(flow().review, Some((today + 3.days()).to_string()));
    assert_eq!(w.review_queue(today).len(), 1);
    assert!(has("Product launch"));
    w.undo();
    wait(|| !w.busy.get());
    assert_eq!(flow().last_review, None);
    assert_eq!(w.review_queue(today).len(), 2);
    w.window.close();
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn three_workspaces_and_filing() -> Result<()> {
    let (_app, g, db, _, _) = test_mailboxes()?;
    let cfg = g.cfg();
    let acct = cfg.pim_account(thurn_core::config::LOCAL_PIM)?;
    thurn_core::send::block_on(cal::create_collection(
        &acct,
        &g.paths,
        cal::CollectionKind::Tasks,
        None,
        "Work",
        "",
    ))?;
    let c = cal::calendars(&db)?.into_iter().find(|c| c.has_tasks()).unwrap();
    let today = jiff::Zoned::now().date();
    let plan = today + 2.days();
    let due = today + 4.days();
    let seed = |title: &str, tags: &[&str]| {
        TaskAction::Create(
            c.task_list_id(),
            TaskEdit {
                title: Some(title.into()),
                categories: Some(tags.iter().map(|s| s.to_string()).collect()),
                planned: Some(Some(plan)),
                deadline: Some(Some(TaskDate::Day(due))),
                ..Default::default()
            },
            cal::Workflow {
                inbox: true,
                ..Default::default()
            },
        )
    };
    cal::save_tasks(
        &g.paths,
        &cfg,
        &[seed("Estimate", &["Phone", "Alex"]), seed("Another", &["Phone"])],
    )?;
    let w = g.tasks_window();
    wait(|| w.window.is_mapped());
    let open = |v: &str| {
        let index = *w
            .targets
            .borrow()
            .iter()
            .find(|(_, (name, s))| name == v && s.is_none())
            .unwrap()
            .0;
        let row = w.nav.row_at_index(index).unwrap();
        w.nav.emit_by_name::<()>("row-activated", &[&row]);
    };
    let rows = |title: &str| -> Vec<gtk::ListBoxRow> {
        let m = w.model();
        w.visible
            .borrow()
            .iter()
            .enumerate()
            .filter_map(|(n, i)| {
                i.filter(|&i| m.items[i].task.summary == title)
                    .and_then(|_| w.list.row_at_index(n as i32))
            })
            .collect()
    };
    let select = |title: &str| {
        w.list.unselect_all();
        let r = rows(title)[0].clone();
        w.list.select_row(Some(&r));
        r.grab_focus();
        r
    };
    let settle = || wait(|| !w.busy.get());
    open("Inbox");
    select("Estimate");
    let original = w.selected_ids();
    let entry = w.editing.borrow().as_ref().unwrap().title().unwrap();
    entry.set_text("Pending");
    w.list.unselect_all();
    w.list.select_row(Some(&rows("Another")[0]));
    w.search.set_text("Another");
    w.draw();
    w.refresh();
    assert_eq!(w.selected_ids(), original);
    assert_eq!(entry.text(), "Pending");
    w.search.set_text("");
    w.cancel();
    w.details.set_active(false);
    let r = select("Estimate");
    w.quick_pick(true);
    let pop = crate::local_pim_test::wait_for_popup(r.upcast_ref());
    let e = find(pop.upcast_ref(), &|_: &gtk::Entry| true).unwrap();
    e.set_text("Renewal");
    e.emit_activate();
    settle();
    assert_eq!(rows("Estimate").len(), 0, "{}", w.status.text());
    assert_eq!(w.selected().len(), 1);
    assert!(!w.details.is_active());
    open("Projects");
    assert_eq!(rows("Renewal").len(), 1);
    assert_eq!(rows("Estimate").len(), 1);
    let root = w.model().items.iter().find(|r| r.workflow.project).unwrap().id();
    w.reorganize(|cat| {
        cat.folders.insert("work".into(), "Work".into());
        cat.filing.insert(root.clone(), "work".into());
        let parent = cat.insert("People", "");
        let a = cat.find("Alex").unwrap();
        cat.tags.get_mut(&a).unwrap().parent = parent;
    });
    open("folder:work");
    assert_eq!(rows("Estimate").len(), 1);
    open("Tags");
    assert_eq!(rows("Estimate").len(), 2);
    let alex = rows("Estimate")
        .into_iter()
        .find(|r| w.place(r).unwrap().group == w.prefs.borrow().organize.find("Alex").unwrap())
        .unwrap();
    w.list.unselect_all();
    w.list.select_row(Some(&alex));
    let place = w.selected_places();
    w.show_project();
    assert_eq!(w.prefs.borrow().view, format!("project:{root}"));
    w.go_back();
    assert_eq!(w.selected_places()[0].group, place[0].group);
    let r = select("Another");
    w.quick_pick(false);
    let pop = crate::local_pim_test::wait_for_popup(r.upcast_ref());
    let e = find(pop.upcast_ref(), &|_: &gtk::Entry| true).unwrap();
    e.set_text("Alex");
    e.emit_activate();
    e.set_text("Billing");
    e.emit_activate();
    find(pop.upcast_ref(), &|b: &gtk::Button| {
        b.label().as_deref() == Some("Apply Tags")
    })
    .unwrap()
    .emit_clicked();
    settle();
    assert_eq!(rows("Another").len(), 3, "{}", w.status.text());
    let phone = |title: &str| {
        rows(title)
            .into_iter()
            .find(|r| w.place(r).unwrap().group == w.prefs.borrow().organize.find("Phone").unwrap())
            .unwrap()
    };
    w.list.unselect_all();
    w.list.select_row(Some(&phone("Estimate")));
    let target = phone("Another");
    let before = phone("Estimate").index() < target.index();
    assert!(w.order_tag("drop", Some((&target, before))));
    assert_ne!(phone("Estimate").index() < phone("Another").index(), before);
    w.reorganize(|cat| {
        cat.selected = [cat.find("Alex").unwrap(), cat.find("Billing").unwrap()]
            .into_iter()
            .collect();
        cat.all = true;
    });
    assert!(rows("Estimate").is_empty());
    assert_eq!(rows("Another").len(), 2);
    w.reorganize(|cat| {
        cat.selected.clear();
        cat.all = false;
    });
    open("Upcoming");
    assert_eq!(rows("Estimate").len(), 2);
    w.search.set_text("estimate");
    w.draw();
    let friday = rows("Estimate").pop().unwrap();
    w.list.select_row(Some(&friday));
    w.show_project();
    assert_eq!(w.search.text(), "");
    w.go_back();
    assert_eq!(w.search.text(), "estimate");
    assert_eq!(w.selected_places()[0].group, due.to_string());
    w.search.set_text("");
    w.draw();
    w.list.unselect_all();
    for r in rows("Estimate") {
        w.list.select_row(Some(&r));
    }
    assert_eq!(w.selected_places().len(), 2);
    assert_eq!(w.selected_ids(), original);
    w.complete(&w.selected(), true, false);
    settle();
    assert!(rows("Estimate").is_empty());
    let key = w.prefs.borrow().organize.find("Phone").unwrap();
    w.prefs
        .borrow_mut()
        .saved
        .push(("Calls".into(), "tag:Phone".into(), "tag:Phone".into(), 0).into());
    w.apply_tag(
        &key,
        "Phone",
        Some("Call back".into()),
        &HashSet::from([c.id]),
        &w.model(),
    );
    settle();
    assert_eq!(w.prefs.borrow().saved[0].query, "tag:\"Call back\"");
    assert!(
        w.model()
            .items
            .iter()
            .filter(|r| !r.workflow.project)
            .all(|r| organize::has(r, "Call back"))
    );
    w.apply_tag(&key, "Call back", None, &HashSet::from([c.id]), &w.model());
    settle();
    assert_eq!(w.model().items.len(), 3);
    assert!(!w.model().items.iter().any(|r| organize::has(r, "Call back")));
    w.undo();
    settle();
    assert_eq!(w.prefs.borrow().organize.tags[&key].name, "Call back");
    w.undo();
    settle();
    assert_eq!(w.prefs.borrow().organize.tags[&key].name, "Phone");
    assert_eq!(w.prefs.borrow().saved[0].query, "tag:Phone");
    w.undo();
    settle();
    assert_eq!(rows("Estimate").len(), 2);
    open("Tags");
    w.reorganize(|cat| {
        cat.insert("Unused", "");
    });
    w.window.close();
    let again = g.tasks_window();
    assert!(again.prefs.borrow().organize.find("Unused").is_some());
    assert!(again.prefs.borrow().organize.filing.contains_key(&root));
    again.window.close();
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn file_ten_tasks_without_leaving_inbox() -> Result<()> {
    let (_app, g, db, _, _) = test_mailboxes()?;
    let cfg = g.cfg();
    let acct = cfg.pim_account(thurn_core::config::LOCAL_PIM)?;
    thurn_core::send::block_on(cal::create_collection(
        &acct,
        &g.paths,
        cal::CollectionKind::Tasks,
        None,
        "Projects",
        "",
    ))?;
    let c = cal::calendars(&db)?.into_iter().find(|c| c.has_tasks()).unwrap();
    let create = |title: String, inbox| {
        TaskAction::Create(
            c.task_list_id(),
            TaskEdit {
                title: Some(title),
                ..Default::default()
            },
            cal::Workflow {
                inbox,
                project: !inbox,
                ..Default::default()
            },
        )
    };
    let mut tasks = vec![create("Client renewal".into(), false)];
    tasks.extend((1..=10).map(|n| create(format!("Work item {n}"), true)));
    cal::save_tasks(&g.paths, &cfg, &tasks)?;
    let w = g.tasks_window();
    wait(|| w.window.is_mapped());
    w.details.set_active(false);
    w.prefs.borrow_mut().view = "Inbox".into();
    w.redraw(&[]);
    w.list.select_row(w.list.row_at_index(0).as_ref());
    w.focus_selection();
    let keys = w
        .list
        .observe_controllers()
        .iter::<glib::Object>()
        .flatten()
        .find_map(|o| o.downcast::<gtk::EventControllerKey>().ok())
        .unwrap();
    for n in (1..=10).rev() {
        wait(|| w.list.row_at_index(0).is_some_and(|r| r.height() > 0));
        assert_eq!(w.visible.borrow().len(), n);
        let row = w.list.selected_rows()[0].clone();
        assert_eq!(gtk::prelude::GtkWindowExt::focus(&w.window), Some(row.clone().upcast()));
        assert!(keys.emit_by_name::<bool>("key-pressed", &[&gdk::Key::p, &0u32, &gdk::ModifierType::empty()]));
        let pop = crate::local_pim_test::wait_for_popup(row.upcast_ref());
        let e = find(pop.upcast_ref(), &|_: &gtk::Entry| true).unwrap();
        e.set_text("renew");
        e.emit_activate();
        wait(|| !w.busy.get());
        assert!(!w.details.is_active());
        assert_eq!(w.prefs.borrow().view, "Inbox");
        assert_eq!(w.visible.borrow().len(), n - 1, "{}", w.status.text());
    }
    w.undo();
    wait(|| !w.busy.get());
    assert_eq!(w.visible.borrow().len(), 1);
    w.window.close();
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn project_commands_and_scoped_tags() -> Result<()> {
    let (_app, g, db, _, _) = test_mailboxes()?;
    let cfg = g.cfg();
    let acct = cfg.pim_account(thurn_core::config::LOCAL_PIM)?;
    for name in ["Personal", "Business"] {
        thurn_core::send::block_on(cal::create_collection(
            &acct,
            &g.paths,
            cal::CollectionKind::Tasks,
            None,
            name,
            "",
        ))?;
    }
    let lists: Vec<_> = cal::calendars(&db)?.into_iter().filter(|c| c.has_tasks()).collect();
    let w = g.tasks_window();
    wait(|| w.window.is_mapped());
    w.reorganize(|cat| {
        cat.insert("Call", "");
        cat.folders.insert("f".into(), "Projects".into());
    });
    let create = |i: usize, project| {
        TaskAction::Create(
            lists[i].task_list_id(),
            TaskEdit {
                title: Some(if project { "Renewal" } else { "Bill" }.into()),
                categories: (!project).then(|| vec!["Call".into()]),
                ..Default::default()
            },
            cal::Workflow {
                project,
                ..Default::default()
            },
        )
    };
    cal::save_tasks(
        &g.paths,
        &cfg,
        &[create(0, true), create(1, true), create(0, false), create(1, false)],
    )?;
    w.reload();
    let id = w.model().items.iter().find(|r| r.workflow.project).unwrap().id();
    let target = format!("project:{id}");
    let item = || w.model().items.iter().find(|r| r.id() == id).unwrap().clone();
    let command = |target: &str, title: &str| {
        let menu = column();
        assert!(w.organization_menu(&menu, target));
        let l = find(menu.upcast_ref(), &|l: &gtk::Label| l.text() == title).unwrap();
        l.parent().and_downcast::<gtk::Button>().unwrap().emit_clicked();
        wait(|| !w.busy.get());
    };
    command(&target, "Rename Project");
    let inline = find(w.list.upcast_ref(), &|_: &gtk::Entry| true).unwrap();
    inline.set_text("Renewal in progress");
    inline.emit_activate();
    wait(|| !w.busy.get());
    assert_eq!(item().task.summary, "Renewal in progress");
    command(&target, "Pause Project");
    assert!(item().workflow.paused);
    command(&target, "Resume Project");
    assert!(!item().workflow.paused);
    command(&target, "Complete Project");
    assert!(item().finished());
    command(&target, "Reopen Project");
    assert!(!item().finished());
    command("tag:Call", "Drop Tag on This Device");
    assert!(w.prefs.borrow().organize.ordered().is_empty());
    w.reorganize(|c| c.retired = true);
    command("tag:Call", "Restore Tag");
    let key = w.prefs.borrow().organize.find("Call").unwrap();
    w.apply_tag(
        &key,
        "Call",
        Some("Phone".into()),
        &HashSet::from([lists[0].id]),
        &w.model(),
    );
    wait(|| !w.busy.get());
    let has = |i: usize, tag: &str| {
        w.model()
            .items
            .iter()
            .any(|r| r.task.calendar == lists[i].id && organize::has(r, tag))
    };
    assert!(has(0, "Phone") && !has(0, "Call"));
    assert!(has(1, "Call") && !has(1, "Phone"));
    assert_eq!(w.prefs.borrow().organize.find("Call"), Some(key));
    w.window.close();
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn review_and_today_keep_the_current_position() -> Result<()> {
    let (_app, g, db, ..) = test_mailboxes()?;
    let cfg = g.cfg();
    let acct = cfg.pim_account(thurn_core::config::LOCAL_PIM)?;
    thurn_core::send::block_on(cal::create_collection(
        &acct,
        &g.paths,
        cal::CollectionKind::Tasks,
        None,
        "Work",
        "",
    ))?;
    let c = cal::calendars(&db)?.remove(0);
    let today = jiff::Zoned::now().date();
    let seed = ["A", "B", "C"]
        .into_iter()
        .enumerate()
        .map(|(i, name)| {
            TaskAction::Create(
                c.task_list_id(),
                TaskEdit {
                    title: Some(name.into()),
                    planned: Some(Some(today)),
                    order: Some(i as i64 * 1024),
                    ..Default::default()
                },
                cal::Workflow {
                    project: true,
                    review: Some((today - (2 - i as i64).days()).to_string()),
                    ..Default::default()
                },
            )
        })
        .collect::<Vec<_>>();
    cal::save_tasks(&g.paths, &cfg, &seed)?;
    let w = g.tasks_window();
    wait(|| w.window.is_mapped());
    let model = w.model();
    let current = |i: usize| {
        assert_eq!(
            w.reviewing.borrow().as_ref(),
            Some(&model.items[i].id()),
            "{}",
            w.status.text()
        )
    };
    w.prefs.borrow_mut().view = "Review".into();
    w.reviewing.replace(Some(model.items[1].id()));
    w.navigation();
    w.draw();
    let settle = || wait(|| !w.busy.get());
    for i in [1, 2] {
        current(i);
        w.mark_reviewed(&[i]);
        settle();
    }
    current(0);
    for i in [2, 1] {
        w.undo();
        settle();
        current(i);
        assert_eq!(w.model().items[i].workflow, model.items[i].workflow);
    }
    let item = &model.items[1];
    let mut flow = item.workflow.clone();
    flow.review = Some((today + 5.days()).to_string());
    w.submit(
        vec![TaskAction::Edit(Box::new(item.clone()), TaskEdit::default(), flow)],
        false,
    );
    settle();
    current(2);
    assert!(w.model().items[1].workflow.last_review.is_none());
    w.undo();
    settle();
    current(1);
    // Simulate a concurrent workflow update. A rejected save must not advance.
    let mut changed = item.workflow.clone();
    changed.flagged = true;
    cal::save_tasks(
        &g.paths,
        &cfg,
        &[TaskAction::Edit(Box::new(item.clone()), TaskEdit::default(), changed)],
    )?;
    w.mark_reviewed(&[1]);
    settle();
    current(1);
    assert!(w.status.text().contains("changed"), "{}", w.status.text());
    w.prefs.borrow_mut().view = "Today".into();
    w.prefs.borrow_mut().hide_events = true;
    w.reload();
    let row = |n| w.list.row_at_index(n).unwrap();
    let check = || find(row(2).upcast_ref(), &|_: &gtk::CheckButton| true).unwrap();
    wait(|| row(3).height() > 0);
    let y = || row(3).compute_bounds(&w.list).unwrap().y();
    let before = y();
    check().set_active(true);
    assert!(w.busy.get());
    w.complete(&[1], true, false);
    wait(|| !w.busy.get() && row(3).height() > 0);
    assert_eq!(w.undo.borrow().len(), 1);
    assert!(check().is_active());
    assert_eq!(y(), before);
    assert!(w.clear_done.is_visible());
    w.reload();
    assert!(check().is_active());
    w.undo();
    settle();
    assert!(!check().is_active());
    assert_eq!(w.selected_ids(), [item.id()]);
    row(2).grab_focus();
    let keys = w
        .list
        .observe_controllers()
        .iter::<glib::Object>()
        .flatten()
        .find_map(|o| o.downcast::<gtk::EventControllerKey>().ok())
        .unwrap();
    assert!(keys.emit_by_name::<bool>("key-pressed", &[&gdk::Key::space, &0u32, &gdk::ModifierType::empty()]));
    settle();
    assert!(check().is_active());
    assert!(row(3).has_focus() && row(3).is_selected(), "{}", w.status.text());
    check().set_active(false);
    settle();
    assert!(!check().is_active());
    check().set_active(true);
    settle();
    w.clear_done.emit_clicked();
    assert_eq!(w.selected_ids(), [model.items[2].id()]);
    assert_eq!(w.visible.borrow().len(), 3);
    w.undo();
    settle();
    assert_eq!(w.selected_ids(), [item.id()]);
    w.window.close();
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn today_offline_completion_and_rejection() -> Result<()> {
    let (_app, g, db, ..) = test_mailboxes()?;
    let mut cfg = (*g.cfg()).clone();
    let a = &mut cfg.accounts[0];
    let url = "https://127.0.0.1:1/tasks/";
    a.tasks_enabled = Some(true);
    a.cal = Some(thurn_core::config::Dav {
        url: Some(url.into()),
        ..Default::default()
    });
    let name = a.name.clone();
    g.cfg.replace(cfg.into());
    let id = db.upsert_calendar(&name, url, "Remote", "", false, false)?;
    db.set_calendar_components(id, "VTODO")?;
    let day = jiff::Zoned::now().date().strftime("%Y%m%d");
    db.put_event(id,"remote","rev1",&format!("BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VTODO\nUID:t\nSUMMARY:Remote\nDUE;VALUE=DATE:{day}\nEND:VTODO\nEND:VCALENDAR"))?;
    let w = g.tasks_window();
    w.prefs.borrow_mut().view = "Today".into();
    w.prefs.borrow_mut().hide_events = true;
    w.draw();
    wait(|| w.window.is_mapped());
    let check = || {
        find(w.list.upcast_ref(), &|b: &gtk::CheckButton| {
            b.has_css_class("task-complete")
        })
        .unwrap()
    };
    check().set_active(true);
    wait(|| !w.busy.get());
    assert!(check().is_active(), "{}", w.status.text());
    assert!(w.status.text().contains("queued"), "{}", w.status.text());
    assert!(w.model().items[0].task.pending_action().is_some());
    w.undo();
    wait(|| !w.busy.get());
    assert!(!check().is_active());
    db.upsert_calendar(&name, url, "Remote", "", true, false)?;
    check().set_active(true);
    wait(|| !w.busy.get());
    assert!(!check().is_active());
    assert!(w.status.text().contains("cannot edit"), "{}", w.status.text());
    assert!(w.undo.borrow().is_empty());
    w.window.close();
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn capture_mail_then_enter_and_paste_in_place() -> Result<()> {
    let (_app, g, db, folder, _) = test_mailboxes()?;
    let acct = g.cfg().pim_account(thurn_core::config::LOCAL_PIM)?;
    thurn_core::send::block_on(cal::create_collection(
        &acct,
        &g.paths,
        cal::CollectionKind::Tasks,
        None,
        "Work",
        "",
    ))?;
    let row = db.list(&[folder])?.remove(0);
    let pane = g.main_pane();
    pane.p.show_content();
    pane.p.stack.set_visible_child_name("text");
    let buf = pane.p.text.buffer();
    buf.set_text("Excerpt only");
    buf.select_range(&buf.start_iter(), &buf.iter_at_offset(7));
    let before = g.shown.get();
    g.capture_message(&row, Some(&pane));
    let w = g.windows.tasks.borrow().clone().unwrap();
    let dialog = w.quick.borrow().clone().unwrap();
    assert_eq!(dialog.transient_for().unwrap(), g.window);
    assert!(!w.window.is_visible());
    let quote = find(w.form.upcast_ref(), &|b: &gtk::CheckButton| {
        b.label().is_some_and(|s| s.contains("selected email"))
    })
    .unwrap();
    assert!(!quote.is_active());
    quote.set_active(true);
    let title = w.editing.borrow().as_ref().unwrap().title().unwrap();
    title.set_text("First");
    title.emit_activate();
    wait(|| !w.busy.get());
    assert!(
        w.quick.borrow().is_none() && !w.window.is_visible(),
        "{}",
        w.status.text()
    );
    assert_eq!(g.shown.get(), before);
    let first = w.model().items[0].clone();
    assert_eq!(first.task.description, "Excerpt");
    assert!(first.workflow.source.is_some() && first.workflow.inbox);
    g.tasks_window();
    wait(|| w.window.is_mapped());
    w.reveal(&first.id());
    let draft = || find(w.list.upcast_ref(), &|_: &gtk::TextView| true).expect("inline entry");
    let save = |next| {
        w.save_row(next);
        assert!(w.busy.get(), "{}", w.status.text());
        w.save_row(next); // A second activation must not enqueue a duplicate.
        wait(|| !w.busy.get());
        assert_eq!(w.entry.borrow().is_some(), next, "{}", w.status.text());
    };
    let keys = w
        .list
        .observe_controllers()
        .iter::<glib::Object>()
        .flatten()
        .find_map(|o| o.downcast::<gtk::EventControllerKey>().ok())
        .unwrap();
    let press = |key: gdk::Key, mods: gdk::ModifierType| {
        w.focus_selection();
        assert!(keys.emit_by_name::<bool>("key-pressed", &[&key, &0u32, &mods]));
    };
    press(gdk::Key::Return, gdk::ModifierType::empty());
    for title in ["Second", "Third", "Fourth"] {
        draft().buffer().set_text(title);
        save(title != "Fourth");
    }
    let titles = || {
        w.model()
            .items
            .iter()
            .map(|r| r.task.summary.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(titles(), ["First", "Second", "Third", "Fourth"]);
    press(gdk::Key::Return, gdk::ModifierType::SHIFT_MASK);
    draft().buffer().set_text("Child");
    save(false);
    assert_eq!(w.model().context[4].parent, Some(3));
    w.reveal(&first.id());
    let clip = w.list.clipboard();
    clip.set_text("A\n\nB\r\nC");
    press(gdk::Key::v, gdk::ModifierType::CONTROL_MASK);
    wait(|| w.entry.borrow().is_some());
    // A concurrent edit rejects the entire batch. The same draft can be
    // retried once the destination is restored.
    let anchor = w.model().items[0].clone();
    let mut changed = anchor.workflow.clone();
    changed.flagged = true;
    let change = cal::save_tasks(
        &g.paths,
        &g.cfg(),
        &[TaskAction::Edit(Box::new(anchor), TaskEdit::default(), changed)],
    )?;
    w.save_row(false);
    wait(|| !w.busy.get());
    assert!(
        w.entry.borrow().is_some() && w.status.text().contains("Destination changed"),
        "{}",
        w.status.text()
    );
    assert_eq!(cal::task_items(&db, &w.model().lists)?.len(), 5);
    change.undo_local(&g.paths)?;
    save(false);
    assert_eq!(titles(), ["First", "A", "B", "C", "Second", "Third", "Fourth", "Child"]);
    w.undo();
    wait(|| !w.busy.get());
    assert_eq!(titles(), ["First", "Second", "Third", "Fourth", "Child"]);
    w.reveal(&first.id());
    let notes = find(w.form.upcast_ref(), &|_: &gtk::TextView| true).unwrap();
    notes
        .buffer()
        .select_range(&notes.buffer().start_iter(), &notes.buffer().end_iter());
    clip.set_text("One\nTwo");
    notes.grab_focus();
    assert!(!keys.emit_by_name::<bool>("key-pressed", &[&gdk::Key::v, &0u32, &gdk::ModifierType::CONTROL_MASK]));
    notes.emit_by_name::<()>("paste-clipboard", &[]);
    wait(|| w.dirty.get());
    w.save_form(false);
    wait(|| !w.busy.get());
    assert_eq!(w.model().items.len(), 5);
    assert_eq!(w.model().items[0].task.description, "One\nTwo");
    w.window.close();
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn quick_fields_and_blocker_navigation() -> Result<()> {
    let (_app, g, db, ..) = test_mailboxes()?;
    let cfg = g.cfg();
    let acct = cfg.pim_account(thurn_core::config::LOCAL_PIM)?;
    for name in ["Local", "Other"] {
        thurn_core::send::block_on(cal::create_collection(
            &acct,
            &g.paths,
            cal::CollectionKind::Tasks,
            None,
            name,
            "",
        ))?;
    }
    let lists = cal::calendars(&db)?;
    let id = lists[0].task_list_id();
    let today = jiff::Zoned::now().date();
    cal::save_tasks(
        &g.paths,
        &cfg,
        &[TaskAction::Create(
            id,
            TaskEdit {
                title: Some("Cook".into()),
                deadline: Some(Some(TaskDate::Day(today))),
                ..Default::default()
            },
            cal::Workflow {
                project: true,
                sequential: true,
                ..Default::default()
            },
        )],
    )?;
    let parent = cal::task_items(&db, &lists)?.remove(0);
    let make = |n: usize, name: &str| {
        TaskAction::Create(
            if n == 2 { lists[1].task_list_id() } else { id },
            TaskEdit {
                title: Some(name.into()),
                categories: Some(vec![name.into()]),
                order: Some(n as i64),
                parent: (n != 2).then(|| Some(parent.task.binding.clone())),
                start: (n == 0).then(|| Some(TaskDate::Day(today + 1.day()))),
                ..Default::default()
            },
            cal::Workflow {
                flagged: n == 0,
                ..Default::default()
            },
        )
    };
    cal::save_tasks(
        &g.paths,
        &cfg,
        &[make(0, "Buy"), make(1, "Bake"), make(2, "Other task")],
    )?;
    let w = g.tasks_window();
    wait(|| w.window.is_mapped());
    let select = |names: &[&str]| {
        w.list.unselect_all();
        for name in names {
            let i = w
                .visible
                .borrow()
                .iter()
                .position(|p| p.is_some_and(|i| w.model().items[i].task.summary == *name))
                .unwrap();
            w.list.select_row(w.list.row_at_index(i as i32).as_ref());
        }
    };
    let item = |name: &str| w.model().items.iter().find(|r| r.task.summary == name).unwrap().clone();
    let action = |p: &gtk::Widget, name: &str| {
        find(p, &|b: &gtk::Button| b.label().as_deref() == Some(name))
            .unwrap()
            .emit_clicked()
    };
    select(&["Bake"]);
    let i = w.single().unwrap();
    assert!(
        w.model()
            .block_reason(i)
            .unwrap()
            .0
            .contains("Waiting for Buy · Deferred")
    );
    assert!(search::matches(&w.model(), i, &["is:blocked".into()], today));
    action(w.form.upcast_ref(), "Show Blocker");
    assert_eq!(w.selected_ids(), [item("Buy").id()]);
    w.go_back();
    assert_eq!(w.selected_ids(), [item("Bake").id()]);
    w.arrange("up");
    wait(|| !w.busy.get());
    select(&["Bake"]);
    assert!(
        search::matches(&w.model(), w.single().unwrap(), &["is:first".into()], today),
        "{}",
        w.status.text()
    );
    let project = item("Cook");
    let mut paused = project.workflow.clone();
    paused.paused = true;
    w.submit(
        vec![TaskAction::Edit(Box::new(project), TaskEdit::default(), paused)],
        false,
    );
    wait(|| !w.busy.get());
    select(&["Bake"]);
    assert!(
        find(w.form.upcast_ref(), &|l: &gtk::Label| l
            .text()
            .contains("Paused by Cook"))
        .is_some()
    );
    assert!(!item("Bake").workflow.paused && item("Bake").task.deadline.is_none());
    w.details.set_active(false);
    select(&["Buy", "Bake"]);
    w.toggle_flags();
    wait(|| !w.busy.get());
    assert!(item("Buy").workflow.flagged && item("Bake").workflow.flagged);
    let popup = || crate::local_pim_test::wait_for_popup(w.list.selected_rows()[0].upcast_ref());
    select(&["Buy", "Bake"]);
    w.quick_pick(false);
    let pop = popup();
    let input = find(pop.upcast_ref(), &|_: &gtk::Entry| true).unwrap();
    input.set_text("Shared");
    input.emit_activate();
    action(pop.upcast_ref(), "Apply Tags");
    wait(|| !w.busy.get());
    for name in ["Buy", "Bake"] {
        assert_eq!(item(name).task.categories, [name, "Shared"], "{}", w.status.text());
    }
    select(&["Buy", "Bake"]);
    w.pick_dates(true);
    let pop = popup();
    action(pop.upcast_ref(), "Today");
    action(pop.upcast_ref(), "Apply");
    wait(|| !w.busy.get());
    assert!(
        ["Buy", "Bake"].iter().all(|name| item(name).planned() == Some(today)),
        "{}",
        w.status.text()
    );
    assert!(!w.details.is_active());
    // Swap one list's capabilities in the fixture without touching its storage.
    select(&["Buy", "Other task"]);
    let mut model = Model::load(&db, &cfg)?;
    let other = model.index(item("Other task").task.calendar);
    let c = &mut model.lists[other];
    c.account = "second".into();
    c.url = "https://127.0.0.1:1/tasks".into();
    c.details.service = cal::Service::GoogleTasks;
    c.details.rights.edit = Some(true);
    model
        .items
        .iter_mut()
        .find(|r| r.task.calendar == c.id)
        .unwrap()
        .task
        .binding
        .list = c.task_list_id();
    let list_name = model.labels[other].clone();
    w.model.replace(Rc::new(model));
    w.quick_pick(false);
    assert!(
        w.status.text().contains(&list_name) && w.status.text().contains("Tags unavailable"),
        "{}",
        w.status.text()
    );
    assert!(!w.positions.picking.get() && !w.busy.get());
    w.window.close();
    Ok(())
}
