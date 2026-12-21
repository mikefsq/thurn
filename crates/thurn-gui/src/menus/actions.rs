use super::*;

/// Use Thunderbird's single-key shortcuts when the message list has focus.
pub(crate) fn letter(g: &Rc<Gui>, k: gtk::gdk::Key) -> bool {
    use gtk::gdk::Key;
    match k {
        Key::a => g.act(thurn_core::actions::Target::Archive),
        Key::k => g.toggle_mute(),
        Key::m => g.toggle_flag(store::SEEN),
        Key::s => g.toggle_flag(store::FLAGGED),
        Key::j => activate(g, "junk"),
        _ => return false,
    }
    true
}

pub(super) fn activate(g: &Gui, name: &str) {
    gio::prelude::ActionGroupExt::activate_action(&g.window, name, None);
}

/// Register menu-only commands after the window's shared actions.
pub(crate) fn install(gui: &Rc<Gui>, app: &gtk::Application) {
    let window = gui.window.clone();
    let add = |name: &str, f: crate::GuiAction| crate::add_action(&window, gui, name, f);
    add("new-event", Box::new(|g| g.calendar_window().new_event_now()));
    add("new-task", Box::new(|g| g.tasks_window().capture(false, None, None)));
    add("scheduled", Box::new(|g| g.scheduled_messages()));
    add("open-file", Box::new(|g| g.open_file_dialog()));
    add("save-attachments", Box::new(|g| g.save_all_attachments()));
    add("export-pdf", Box::new(|g| g.output_selected(crate::message_ops::Output::Pdf)));
    add("select-thread", Box::new(|g| {
        if !g.whole_list_ready() { return; }
        g.rows.refilling.set(true);
        let result = g.list.select_conversations();
        g.rows.refilling.set(false);
        if let Err(e) = result { g.set_status(&format!("{e:#}"), true); }
        g.show_selected(false);
    }));
    add("threads-expand", Box::new(|g| { if g.whole_list_ready() { g.list.set_all_open(true); } }));
    add("threads-collapse", Box::new(|g| { if g.whole_list_ready() { g.list.set_all_open(false); } }));
    let a = gio::SimpleAction::new("sort", Some(glib::VariantTy::STRING));
    let w = Rc::downgrade(gui);
    a.connect_activate(move |_, v| {
        let (Some(g), Some(key)) = (w.upgrade(), v.and_then(|v| v.get::<String>())) else { return };
        let order = if matches!(key.as_str(), "date" | "size" | "flag" | "priority" | "attach") { gtk::SortType::Descending } else { gtk::SortType::Ascending };
        g.list.view.sort_by_column(g.list.column(&key), order);
    });
    window.add_action(&a);
    gui.install_layout();
    for (action, expand) in [("folders-expand", true), ("folders-collapse", false)] {
        add(action, Box::new(move |g| {
            g.folder_state.restoring.set(true);
            g.folders.expand_all(expand);
            if expand && g.folders.selected().is_none() && let crate::View::Folder(id) = g.view.get() {
                g.folders.select_folder(id);
            }
            g.folder_state.restoring.set(false);
        }));
    }
    add("go-next-thread", Box::new(|g| g.go_thread(true)));
    add("go-prev-thread", Box::new(|g| g.go_thread(false)));
    add("go-back", Box::new(|g| g.go_history(true)));
    add("go-forward", Box::new(|g| g.go_history(false)));
    add("go-folder", Box::new(|g| g.go_folder_dialog()));
    add("folder-next", Box::new(|g| g.folders.step(true)));
    add("folder-prev", Box::new(|g| g.folders.step(false)));
    add("today", Box::new(|g| g.calendar_window().go_today()));
    add("sync-folder", Box::new(|g| match g.command_folder() {
        Some(f) => {
            g.engine.check_now(Some(&f.account), Some(&f.name));
            g.set_status(&format!("checking {} for new mail…", f.name), false);
        }
        None => {
            g.engine.check_now(None, None);
            g.set_status("checking for new mail…", false);
        }
    }));
    add("saved-search-new", Box::new(|g| g.new_saved_search()));
    add("reindex-folder", Box::new(|g| g.reindex_folder()));
    add("open-window", Box::new(|g| {
        if let Some(r) = g.list.selected() {
            msgwin::MessageWindow::open(g, r);
        }
    }));
    add("copy", Box::new(|g| g.copy_dialog()));
    add("open-conversation", Box::new(|g| {
        if let Some(r) = g.list.selected() {
            msgwin::MessageWindow::open_conversation(g, r);
        }
    }));
    // Send Again copies the original recipients, body and attachments into a fresh composition.
    add("send-again", Box::new(|g| g.compose_from_message("send-again")));
    add("move-again", Box::new(|g| {
        let last = g.menu_state.last_move.borrow().clone();
        match last {
            Some((acct, folder)) => {
                let destination = g.folder_state.list.borrow().iter().find(|f| f.selectable && f.account == acct && f.name == folder).cloned();
                if let Some(f) = destination { g.transfer_to(g.selected_ids(false), f, true); }
                else { g.set_status("The previous destination folder is unavailable", true); }
            }
            None => g.set_status("nothing moved yet (Move To… first)", false),
        }
    }));
    add("rule-from-message", Box::new(|g| {
        if let Some(row) = g.list.selected() { g.rule_from_message(&row); }
        else { g.set_status("Select one message to create a rule.", false); }
    }));
    add("apply-rules", Box::new(|g| {
        let ids = g.selected_ids(false);
        g.apply_rules(ids, "the selected messages");
    }));
    add("tasks", Box::new(|g| { g.tasks_window(); }));
    add("task-from-message", Box::new(|g| {
        if let Some(row) = g.list.selected() { g.task_from_message(&row); }
        else { g.set_status("Select a message first.", false); }
    }));
    add("cal-import", Box::new(|g| g.calendar_window().import()));
    add("cal-export", Box::new(|g| g.calendar_window().export()));
    add("rules", Box::new(|g| settings::Settings::open_rules(g, None)));
    add("run-rules-folder", Box::new(|g| {
        if !g.whole_list_ready() { return; }
        let ids = g.list.all_ids();
        g.apply_rules(ids, "this folder");
    }));
    add("stored-files", Box::new(crate::sharing::open_stored_files));
    add("doctor", Box::new(|g| g.connection_doctor()));
    add("accounts-export", Box::new(|g| g.export_accounts()));
    add("accounts-import", Box::new(|g| g.import_accounts()));
    add("copy-diagnostics", Box::new(|g| g.copy_diagnostics(None)));
    add("open-log", Box::new(|g| open_path(&g.paths.log())));
    add("open-data", Box::new(|g| open_path(&g.paths.data_dir)));
    add("shortcuts", Box::new(|g| shortcuts_window(&g.window)));
    add("about", Box::new(about));

    #[cfg(target_os = "macos")]
    crate::add_action(app, gui, "minimize", |g| {
        if let Some(w) = g.application.upgrade().and_then(|a| a.active_window()).filter(|w| w.is_visible()) {
            w.minimize();
        }
    });
    // Resolve the target window when the action runs.
    let a = gio::SimpleAction::new("close-window", None);
    let ap = app.clone();
    a.connect_activate(move |_, _| {
        // GTK can still report the hidden Mail window until the compositor
        // focuses another window. Close the most recent visible one.
        if let Some(w) = ap.active_window().filter(|w| w.is_visible())
            .or_else(|| ap.windows().into_iter().find(|w| w.is_visible()))
        {
            w.close();
        }
    });
    app.add_action(&a);
    crate::add_action(app, gui, "paste-quote", |g| {
        let front = g.window.application().and_then(|app| app.active_window());
        let c = g.send_queue.composers.borrow().iter().find(|c| Some(c.window()) == front.as_ref()).cloned();
        match c {
            Some(c) => c.paste_quoted(),
            None => {
                g.start_compose("compose");
                let c = g.send_queue.composers.borrow().last().cloned();
                if let Some(c) = c {
                    glib::idle_add_local_once(move || c.paste_quoted());
                }
            }
        }
    });
    crate::add_action(app, gui, "main-window", |g| g.window.present());
    let a = gio::SimpleAction::new("front", None);
    let ap = app.clone();
    a.connect_activate(move |_, _| {
        for w in ap.windows().iter().rev() {
            w.present();
        }
    });
    app.add_action(&a);
    let a = gio::SimpleAction::new("window", Some(glib::VariantTy::INT32));
    let ap = app.clone();
    a.connect_activate(move |_, v| {
        let i = v.and_then(|v| v.get::<i32>()).unwrap_or(-1);
        if let Some(w) = usize::try_from(i).ok().and_then(|i| windows(&ap).into_iter().nth(i)) {
            w.present();
        }
    });
    app.add_action(&a);
    // Refresh the menu when the window list changes, including windows outside the application.
    let list = gtk::Window::toplevels();
    let weak = app.downgrade();
    let pending = Rc::new(std::cell::Cell::new(false));
    let update = move || {
        if pending.replace(true) { return; }
        let (pending, weak) = (pending.clone(), weak.clone());
        glib::idle_add_local_once(move || {
            pending.set(false);
            if let Some(app) = weak.upgrade() { fill_windows(&app); }
        });
    };
    let watch = move |list: &gio::ListModel, first: u32, count: u32| {
        for i in first..first + count {
            if let Some(w) = list.item(i).and_downcast::<gtk::Window>() {
                let title = update.clone();
                w.connect_title_notify(move |_| title());
                let visible = update.clone();
                w.connect_visible_notify(move |_| visible());
            }
        }
        update();
    };
    watch(&list, 0, list.n_items());
    list.connect_items_changed(move |list, first, _, count| watch(list, first, count));

    refresh_accounts(gui);
    let a = gio::SimpleAction::new("sync-account", Some(glib::VariantTy::STRING));
    let w = Rc::downgrade(gui);
    a.connect_activate(move |_, v| {
        let (Some(g), Some(name)) = (w.upgrade(), v.and_then(|v| v.get::<String>())) else { return };
        g.engine.check_now(Some(&name), None);
        g.set_status(&format!("{}: checking for new mail…", g.account_label(&name)), false);
    });
    window.add_action(&a);

    let w = Rc::downgrade(gui);
    gui.list.selection.connect_selection_changed(move |_, _, _| {
        let Some(g) = w.upgrade() else { return };
        let now = g.list.selected().map(|r| r.id);
        let st = &g.menu_state;
        if now.is_none() || now == st.current.get() {
            return;
        }
        if !st.stepping.get()
            && let Some(prev) = st.current.get()
        {
            st.back.borrow_mut().push(prev);
            st.forward.borrow_mut().clear();
        }
        st.current.set(now);
    });
}

/// Track open windows for the Window menu.
pub(super) fn windows(_app: &gtk::Application) -> Vec<gtk::Window> {
    gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Window>().ok())
        .filter(|w| w.is_visible() && w.title().is_some_and(|t| !t.is_empty()))
        .collect()
}

thread_local! {
    static LISTED: RefCell<Vec<String>> = const { RefCell::new(vec![]) };
}

pub(super) fn fill_windows(app: &gtk::Application) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(g) = crate::GUI.with(|g| g.borrow().clone()) { g.tray.update(&g); }
    let list = windows(app);
    let titles: Vec<String> = list.iter().map(|w| w.title().map(|t| t.to_string()).unwrap_or_default()).collect();
    if LISTED.with(|l| *l.borrow() == titles) {
        return;
    }
    LISTED.with(|l| *l.borrow_mut() = titles.clone());
    WINDOWS.with(|m| {
        m.remove_all();
        for (i, title) in titles.iter().enumerate() {
            let item = gio::MenuItem::new(Some(title), None);
            item.set_action_and_target_value(Some("app.window"), Some(&(i as i32).to_variant()));
            m.append_item(&item);
        }
    });
}
