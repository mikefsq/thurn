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
    assert_eq!(*w.visible.borrow(), [0]);
    w.search.set_text("pack");
    w.draw();
    assert_eq!(*w.visible.borrow(), [0, 1]);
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
    assert_eq!(*w.visible.borrow(), [0]);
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
        .push(("Packing".into(), "All Tasks".into(), "pack".into(), 1));
    w.prefs.borrow_mut().collapsed.insert(project.clone());
    w.window.close();
    wait(|| g.windows.tasks.borrow().is_none());
    assert!(db.state("", PREFS)?.is_some());
    let again = g.tasks_window();
    assert!(again.prefs.borrow().collapsed.contains(&project));
    let row = again.nav.row_at_index(9).unwrap();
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
