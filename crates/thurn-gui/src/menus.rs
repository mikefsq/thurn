//! Desktop menus and dialogs, including Connection Doctor, Keyboard Shortcuts, and
//! About.

use crate::{Gui, msgwin, settings};
use gtk::prelude::*;
use gtk::{gio, glib};
use thurn_core::store;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Retain recent move destinations and message history for navigation.
#[derive(Default)]
pub(crate) struct State {
    pub last_move: RefCell<Option<(String, String)>>,
    back: RefCell<Vec<i64>>,
    forward: RefCell<Vec<i64>>,
    current: Cell<Option<i64>>,
    stepping: Cell<bool>,
}

thread_local! {
    /// Filled once the accounts are known: File → Get New Messages.
    static ACCOUNTS: gio::Menu = gio::Menu::new();
    static WINDOWS: gio::Menu = gio::Menu::new();
}

fn section(items: &[(&str, &str)]) -> gio::Menu {
    let m = gio::Menu::new();
    for (label, action) in items {
        m.append(Some(label), Some(action));
    }
    m
}

fn menu(sections: &[gio::Menu]) -> gio::Menu {
    let m = gio::Menu::new();
    for s in sections {
        m.append_section(None, s);
    }
    m
}

pub(crate) const COLUMNS: &[(&str, &str)] = &[
    ("account", "Account"),
    ("attach", "Attachments"),
    ("from", "Correspondents"),
    ("date", "Date"),
    ("flag", "Flags"),
    ("mailbox", "Mailbox"),
    ("priority", "Priority"),
    ("to", "Recipients"),
    ("size", "Size"),
    ("status", "Status"),
    ("tags", "Tags"),
];

fn column_choices() -> gio::Menu {
    let choices = gio::Menu::new();
    for (key, label) in COLUMNS {
        choices.append(Some(label), Some(&format!("win.col-{key}")));
    }
    choices
}

fn sort_choices() -> gio::Menu {
    let sort = gio::Menu::new();
    for &(key, label) in COLUMNS.iter().chain([("subject", "Subject")].iter()) {
        let item = gio::MenuItem::new(Some(label), None);
        item.set_action_and_target_value(Some("win.sort"), Some(&key.to_variant()));
        sort.append_item(&item);
    }
    sort
}

pub(crate) fn column_menu() -> gio::Menu {
    let menu = gio::Menu::new();
    menu.append_section(None, &column_choices());
    menu.append_submenu(Some("Sort By"), &sort_choices());
    menu
}

pub(crate) fn build(app: &gtk::Application) {
    let bar = gio::Menu::new();

    let file = gio::Menu::new();
    let new = section(&[
        ("Message", "win.compose"),
        ("Message from Template…", "win.from-template"),
        ("Event", "win.new-event"),
        ("Task", "win.new-task"),
        ("Folder…", "win.folder-new"),
    ]);
    let s = gio::Menu::new();
    s.append_submenu(Some("New"), &new);
    s.append(Some("Open Message File…"), Some("win.open-file"));
    s.append(Some("Close Window"), Some("app.close-window"));
    file.append_section(None, &s);
    file.append_section(None, &section(&[("Save As…", "win.save-messages"), ("Save Attachments…", "win.save-attachments"), ("Export as PDF…", "win.export-pdf"), ("Print…", "win.print")]));
    let s = gio::Menu::new();
    ACCOUNTS.with(|a| s.append_submenu(Some("Get New Messages for"), a));
    s.append(Some("Get All New Messages"), Some("win.sync"));
    file.append_section(None, &s);
    file.append_section(None, &section(&[("Quit", "app.quit")]));
    bar.append_submenu(Some("_File"), &file);

    let find = section(&[("Find in This Message…", "win.find-message"), ("Find Again", "win.find-next"), ("Find Previous", "win.find-prev"), ("Search Messages…", "win.find")]);
    let e = menu(&[
        section(&[("Undo", "win.edit-undo"), ("Redo", "win.edit-redo")]),
        section(&[("Cut", "win.edit-cut"), ("Copy", "win.edit-copy"), ("Paste", "win.edit-paste"), ("Paste as Quotation", "app.paste-quote"), ("Delete", "win.delete")]),
        section(&[("Select All", "win.edit-select-all"), ("Select Thread", "win.select-thread")]),
    ]);
    let s = gio::Menu::new();
    s.append_submenu(Some("Find"), &find);
    e.append_section(None, &s);
    e.append_section(None, &section(&[("Settings…", "win.settings")]));
    bar.append_submenu(Some("_Edit"), &e);

    let v = gio::Menu::new();
    let s = gio::Menu::new();
    s.append_submenu(Some("Columns"), &column_choices());
    s.append_submenu(Some("Sort By"), &sort_choices());
    s.append_submenu(Some("Threads"), &menu(&[section(&[("Threaded", "win.threads")]), section(&[("Expand All Threads", "win.threads-expand"), ("Collapse All Threads", "win.threads-collapse")])]));
    v.append_section(None, &s);
    let s = gio::Menu::new();
    s.append_submenu(
        Some("Default Message Format"),
        &section(&[
            (if cfg!(has_html_view) { "Clean HTML" } else { "HTML as Text" }, "win.default-body-view::clean"),
            #[cfg(has_html_view)]
            ("Original HTML", "win.default-body-view::original"),
            ("Plain Text", "win.default-body-view::text"),
        ]),
    );
    s.append_submenu(Some("Headers"), &section(&[("All Headers", "win.headers"), ("Message Source", "win.source")]));
    s.append(Some("Links…"), Some("win.links"));
    s.append(Some("Open in Browser"), Some("win.browser"));
    v.append_section(None, &s);
    let s = gio::Menu::new();
    s.append_submenu(Some("Zoom"), &section(&[("Bigger Text", "win.zoom-in"), ("Smaller Text", "win.zoom-out"), ("Actual Size", "win.zoom-reset")]));
    s.append(Some("Folder Pane"), Some("win.folder-pane"));
    v.append_section(None, &s);
    bar.append_submenu(Some("_View"), &v);

    let next = section(&[("Message   (F)", "win.go-next"), ("Unread Message   (N)", "win.go-next-unread"), ("Thread", "win.go-next-thread")]);
    let prev = section(&[("Message   (B)", "win.go-prev"), ("Unread Message   (P)", "win.go-prev-unread"), ("Thread", "win.go-prev-thread")]);
    let g = gio::Menu::new();
    let s = gio::Menu::new();
    s.append_submenu(Some("Next"), &next);
    s.append_submenu(Some("Previous"), &prev);
    g.append_section(None, &s);
    g.append_section(None, &section(&[("Back", "win.go-back"), ("Forward", "win.go-forward")]));
    g.append_section(None, &section(&[("Folder…", "win.go-folder"), ("Previous Folder", "win.folder-prev"), ("Next Folder", "win.folder-next")]));
    g.append_section(None, &section(&[("Today (Calendar)", "win.today")]));
    bar.append_submenu(Some("_Go"), &g);

    bar.append_submenu(
        Some("F_older"),
        &menu(&[
            section(&[("Get Mail for This Folder", "win.sync-folder"), ("Get All New Messages", "win.sync")]),
            section(&[("New Folder…", "win.folder-new"), ("Rename Folder…", "win.folder-rename"), ("Delete Folder…", "win.folder-delete")]),
            section(&[("Mark All Read", "win.folder-read"), ("Empty Trash…", "win.empty-trash"), ("Empty Spam…", "win.empty-junk")]),
            section(&[("Subscriptions…", "win.subscriptions"), ("New Saved Search…", "win.saved-search-new")]),
            section(&[("Rebuild Search Index", "win.reindex-folder")]),
        ]),
    );

    // Reserve position three for the tag submenu populated from configuration.
    let message = gio::Menu::new();
    message.append_section(
        None,
        &section(&[
            ("Reply", "win.reply"),
            ("Reply All", "win.reply-all"),
            ("Reply to List", "win.reply-list"),
            ("Forward", "win.forward"),
            ("Forward as Attachment", "win.forward-attached"),
            ("Redirect…", "win.redirect"),
            ("Edit as New / Edit Draft", "win.edit-new"),
            ("Send Again", "win.send-again"),
        ]),
    );
    message.append_section(None, &section(&[("Open in New Window", "win.open-window"), ("Open in Conversation", "win.open-conversation")]));
    message.append_submenu(
        Some("Mark"),
        &menu(&[section(&[("Read / Unread   (M)", "win.toggle-read")]), section(&[("As Spam   (J)", "win.junk"), ("Folder Read", "win.folder-read")])]),
    );
    message.append_section(None, &crate::marks::menu());
    message.append_section(
        None,
        &section(&[("Archive   (A)", "win.archive"), ("Move To…", "win.move"), ("Copy To…", "win.copy"), ("Move Again", "win.move-again"), ("Delete", "win.delete")]),
    );
    message.append_section(None, &section(&[("Mute Thread   (K)", "win.mute"), ("Block Sender…", "win.block"), ("Add Sender to Address Book", "win.add-sender")]));
    message.append_section(None, &section(&[("Create Rule from Message…", "win.rule-from-message"), ("Apply Rules", "win.apply-rules")]));
    bar.append_submenu(Some("_Message"), &message);

    bar.append_submenu(
        Some("_Tools"),
        &menu(&[
            section(&[("Address Book", "win.address-book"), ("Calendar", "win.calendar")]),
            section(&[("Rules…", "win.rules"), ("Run Rules on Folder", "win.run-rules-folder")]),
            section(&[("OpenPGP and S/MIME Keys…", "win.keys")]),
            section(&[("Activity", "win.activity"), ("Connection Doctor", "win.doctor")]),
            section(&[("Export Accounts…", "win.accounts-export"), ("Import Accounts…", "win.accounts-import")]),
            section(&[("Open Log File", "win.open-log")]),
        ]),
    );

    let w = gio::Menu::new();
    w.append_section(None, &section(&[("Message Viewer", "app.main-window"), ("Bring All to Front", "app.front")]));
    WINDOWS.with(|m| w.append_section(None, m));
    bar.append_submenu(Some("_Window"), &w);

    bar.append_submenu(
        Some("_Help"),
        &menu(&[
            section(&[("Keyboard Shortcuts", "win.shortcuts")]),
            section(&[("Open Log File", "win.open-log"), ("Open Data Folder", "win.open-data"), ("Connection Doctor", "win.doctor")]),
            section(&[("About Thurn", "win.about")]),
        ]),
    );
    app.set_menubar(Some(&bar));

    for (action, keys) in [
        ("win.compose", &["<Control>n"][..]),
        ("win.sync", &["F5"]),
        ("win.find", &["<Control>k", "<Control><Shift>f"]),
        ("win.edit-undo", &["<Control>z"]),
        ("win.edit-redo", &["<Control><Shift>z", "<Control>y"]),
        ("win.edit-cut", &["<Control>x"]),
        ("win.edit-copy", &["<Control>c"]),
        ("win.edit-paste", &["<Control>v"]),
        ("app.paste-quote", &["<Control><Shift>v"]),
        ("win.edit-select-all", &["<Control>a"]),
        ("win.find-next", &["<Control>g", "F3"]),
        ("win.find-prev", &["<Control><Shift>g", "<Shift>F3"]),
        ("win.settings", &["<Control>comma"]),
        ("win.find-message", &["<Control>f"]),
        ("win.print", &["<Control>p"]),
        ("win.save-messages", &["<Control>s"]),
        ("win.open-file", &["<Control>o"]),
        ("app.close-window", &["<Control>w"]),
        ("win.source", &["<Control>u"]),
        ("win.zoom-in", &["<Control>plus", "<Control>equal", "<Control>KP_Add"]),
        ("win.zoom-out", &["<Control>minus", "<Control>KP_Subtract"]),
        ("win.zoom-reset", &["<Control>0", "<Control>KP_0"]),
        ("win.reply", &["<Control>r"]),
        ("win.reply-all", &["<Control><Shift>r"]),
        ("win.reply-list", &["<Control><Shift>l"]),
        ("win.forward", &["<Control>l"]),
        ("win.edit-new", &["<Control>e"]),
        ("win.toggle-read", &["<Control>m"]),
        ("win.toggle-flag", &["<Control>j"]),
        ("win.move", &["<Control><Shift>m"]),
        ("win.move-again", &["<Control><Alt>m"]),
        ("win.go-back", &["<Alt>Left"]),
        ("win.go-forward", &["<Alt>Right"]),
        ("win.folder-prev", &["<Control>bracketleft"]),
        ("win.folder-next", &["<Control>bracketright"]),
        ("win.new-event", &["<Control>i"]),
        ("win.new-task", &["<Control>d"]),
        ("win.address-book", &["<Control><Shift>b"]),
        ("win.calendar", &["<Control><Shift>c"]),
        ("win.shortcuts", &["<Control>question", "F1"]),
        ("app.quit", &["<Control>q"]),
    ] {
        #[cfg(target_os = "macos")]
        let commands: Vec<_> = keys.iter()
            .filter(|key| key.starts_with("<Control>") && **key != "<Control>m") // Cmd+M minimizes.
            .map(|key| key.replace("<Control>", "<Meta>"))
            .collect();
        #[cfg(target_os = "macos")]
        let keys = &commands.iter().map(String::as_str).chain(keys.iter().copied()).collect::<Vec<_>>();
        app.set_accels_for_action(action, keys);
    }
}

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

fn activate(g: &Gui, name: &str) {
    gio::prelude::ActionGroupExt::activate_action(&g.window, name, None);
}

pub(crate) fn refresh_accounts(gui: &Gui) {
    ACCOUNTS.with(|m| {
        m.remove_all();
        for name in gui.cfg().mailbox_names() {
            let i = gio::MenuItem::new(Some(&gui.account_label(name)), None);
            i.set_action_and_target_value(Some("win.sync-account"), Some(&name.to_variant()));
            m.append_item(&i);
        }
    });
}

/// Register menu-only commands after the window's shared actions.
pub(crate) fn install(gui: &Rc<Gui>, app: &gtk::Application) {
    let window = gui.window.clone();
    let add = |name: &str, f: crate::GuiAction| {
        let a = gio::SimpleAction::new(name, None);
        let g = Rc::downgrade(gui);
        a.connect_activate(move |_, _| {
            if let Some(g) = g.upgrade() {
                f(&g);
            }
        });
        window.add_action(&a);
    };
    add("new-event", Box::new(|g| g.calendar_window().new_event_now()));
    add("new-task", Box::new(|g| g.calendar_window().show_tasks(true)));
    add("open-file", Box::new(|g| g.open_file_dialog()));
    add("save-attachments", Box::new(|g| g.save_all_attachments()));
    add("export-pdf", Box::new(|g| g.export_pdf()));
    add("select-thread", Box::new(|g| {
        if !g.whole_list_ready() { return; }
        if let Some(r) = g.list.selected() {
            let ids: Vec<i64> = g.list.thread_of(r.id).iter().map(|r| r.id).collect();
            g.list.select_ids(&ids);
        }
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
    let pane = gio::SimpleAction::new_stateful("folder-pane", None, &true.to_variant());
    let w = Rc::downgrade(gui);
    pane.connect_activate(move |a, _| {
        let Some(g) = w.upgrade() else { return };
        let on = !a.state().and_then(|s| s.get::<bool>()).unwrap_or(true);
        a.set_state(&on.to_variant());
        if let Some(c) = g.folders_paned.start_child() {
            c.set_visible(on);
        }
    });
    window.add_action(&pane);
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
            g.engine.sync_folder(&f.account, &f.name);
            g.set_status(&format!("checking {} for new mail…", f.name), false);
        }
        None => {
            g.engine.sync_now();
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
    add("send-again", Box::new(|g| {
        let Some(r) = g.list.selected() else { return };
        let sent = matches!(g.store.folder_special(r.folder_id).ok().flatten().as_deref(), Some("sent"));
        let raw = g.store.load_body(r.id).ok().flatten();
        let from_me = raw
            .as_deref()
            .and_then(|b| mail_parser::MessageParser::default().parse_headers(b))
            .and_then(|m| m.from().and_then(|a| a.first()).and_then(|a| a.address()).map(str::to_string))
            .is_some_and(|a| g.cfg().accounts.iter().any(|x| x.is_me(&a)));
        if sent || from_me {
            g.compose_from_message("edit");
        } else {
            g.set_status("Send Again is for messages you sent (Edit as New works on any)", false);
        }
    }));
    add("move-again", Box::new(|g| {
        let last = g.menu_state.last_move.borrow().clone();
        match last {
            Some((acct, folder)) => {
                let destination = g.folder_list.borrow().iter().find(|f| f.selectable && f.account == acct && f.name == folder).cloned();
                if let Some(f) = destination { g.transfer_to(g.selected_ids(false), f, true); }
                else { g.set_status("The previous destination folder is unavailable", true); }
            }
            None => g.set_status("nothing moved yet (Move To… first)", false),
        }
    }));
    add("rule-from-message", Box::new(|g| g.rule_from_message()));
    add("apply-rules", Box::new(|g| {
        let ids = g.selected_ids(false);
        g.apply_rules(ids, "the selected messages");
    }));
    add("tasks", Box::new(|g| g.calendar_window().show_tasks(false)));
    add("cal-import", Box::new(|g| g.calendar_window().import_ics()));
    add("cal-export", Box::new(|g| g.calendar_window().export_ics()));
    add("rules", Box::new(|g| settings::Settings::open_rules(g, None)));
    add("run-rules-folder", Box::new(|g| {
        if !g.whole_list_ready() { return; }
        let ids = g.list.all_ids();
        g.apply_rules(ids, "this folder");
    }));
    add("doctor", Box::new(|g| g.connection_doctor()));
    add("accounts-export", Box::new(|g| g.export_accounts()));
    add("accounts-import", Box::new(|g| g.import_accounts()));
    add("open-log", Box::new(|g| open_path(&g.paths.log())));
    add("open-data", Box::new(|g| open_path(&g.paths.data_dir)));
    add("shortcuts", Box::new(|g| shortcuts_window(&g.window)));
    add("about", Box::new(|g| about(&g.window)));

    // Resolve the target window when the action runs.
    let a = gio::SimpleAction::new("close-window", None);
    let ap = app.clone();
    a.connect_activate(move |_, _| {
        if let Some(w) = ap.active_window() {
            w.close();
        }
    });
    app.add_action(&a);
    let a = gio::SimpleAction::new("paste-quote", None);
    let w = Rc::downgrade(gui);
    let ap = app.clone();
    a.connect_activate(move |_, _| {
        let Some(g) = w.upgrade() else { return };
        let front = ap.active_window();
        let c = g.composers.borrow().iter().find(|c| Some(c.window()) == front.as_ref()).cloned();
        match c {
            Some(c) => c.paste_quoted(),
            None => {
                g.start_compose("compose");
                let c = g.composers.borrow().last().cloned();
                if let Some(c) = c {
                    glib::idle_add_local_once(move || c.paste_quoted());
                }
            }
        }
    });
    app.add_action(&a);
    let a = gio::SimpleAction::new("main-window", None);
    let w = Rc::downgrade(gui);
    a.connect_activate(move |_, _| {
        if let Some(g) = w.upgrade() {
            g.window.present();
        }
    });
    app.add_action(&a);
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
        g.engine.sync_account(&name);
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
fn windows(_app: &gtk::Application) -> Vec<gtk::Window> {
    gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Window>().ok())
        .filter(|w| w.is_visible() && w.title().is_some_and(|t| !t.is_empty()))
        .collect()
}

thread_local! {
    static LISTED: RefCell<Vec<String>> = const { RefCell::new(vec![]) };
}

fn fill_windows(app: &gtk::Application) {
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

fn open_path(p: &std::path::Path) {
    let _ = gio::AppInfo::launch_default_for_uri(&gio::File::for_path(p).uri(), None::<&gio::AppLaunchContext>);
}

impl Gui {
    /// Navigate by each thread's first message.
    fn go_thread(&self, forward: bool) {
        if !self.whole_list_ready() { return; }
        let Some(here) = self.list.selected() else { return self.go(forward, false) };
        if let Some(next) = self.list.paged_neighbor(Some(here.id), forward, false, true) {
            return match next { Some(id) => self.list.go_to(id), None => self.set_status("no more threads", false) };
        }
        let rows = self.list.ordered();
        let mine: Vec<i64> = self.list.thread_of(here.id).iter().map(|r| r.id).collect();
        let pos = rows.iter().position(|r| r.id == here.id).unwrap_or(0);
        let found = if forward {
            rows[pos..].iter().find(|r| !mine.contains(&r.id)).map(|r| r.id)
        } else {
            let before = rows[..pos].iter().rev().find(|r| !mine.contains(&r.id));
            before.and_then(|b| self.list.thread_of(b.id).first().map(|r| r.id)).or(before.map(|r| r.id))
        };
        match found {
            Some(id) => self.list.go_to(id),
            None => self.set_status("no more threads", false),
        }
    }

    fn go_history(&self, back: bool) {
        if !self.whole_list_ready() { return; }
        let st = &self.menu_state;
        let (from, to) = if back { (&st.back, &st.forward) } else { (&st.forward, &st.back) };
        let Some(id) = from.borrow_mut().pop() else {
            return self.set_status(if back { "nothing to go back to" } else { "nothing to go forward to" }, false);
        };
        if let Some(cur) = st.current.get() {
            to.borrow_mut().push(cur);
        }
        if !self.list.contains_id(id) {
            return self.set_status("Message not found in this list", false);
        }
        st.stepping.set(true);
        self.list.go_to(id);
        st.current.set(Some(id));
        st.stepping.set(false);
    }

    /// A folder picker (type to filter): every account's folders.
    fn pick_folder(self: &Rc<Self>, title: &str, ok: &str, include: impl Fn(&store::Folder) -> bool, done: impl Fn(&Rc<Gui>, store::Folder) + 'static) {
        let mut folders: Vec<store::Folder> = self.folder_list.borrow().iter().filter(|f| f.selectable && include(f)).cloned().collect();
        folders.sort_by_key(|f| (f.account.to_lowercase(), f.name.to_lowercase()));
        let dlg = gtk::Window::builder().title(title).transient_for(&self.window).modal(true).default_width(420).default_height(480).build();
        let filter = gtk::SearchEntry::builder().placeholder_text("Type to filter folders").build();
        let list = gtk::ListBox::new();
        for (i, f) in folders.iter().enumerate() {
            let text = format!("{} — {}", f.name, self.account_label(&f.account));
            let l = gtk::Label::builder().label(&text).xalign(0.0).margin_start(6).margin_top(2).margin_bottom(2).build();
            let r = gtk::ListBoxRow::new();
            r.set_child(Some(&l));
            r.set_widget_name(&i.to_string());
            r.set_tooltip_text(Some(&text));
            list.append(&r);
        }
        let f2 = filter.clone();
        list.set_filter_func(move |row| {
            let q = f2.text().to_lowercase();
            q.is_empty() || row.tooltip_text().is_some_and(|t| t.to_lowercase().contains(&q))
        });
        let l2 = list.clone();
        filter.connect_search_changed(move |_| {
            l2.invalidate_filter();
            l2.unselect_all();
            let mut i = 0;
            while let Some(r) = l2.row_at_index(i) {
                if r.is_child_visible() {
                    l2.select_row(Some(&r));
                    break;
                }
                i += 1;
            }
        });
        let b = gtk::Box::new(gtk::Orientation::Vertical, 6);
        margins(&b, 8);
        b.append(&filter);
        b.append(&gtk::ScrolledWindow::builder().child(&list).vexpand(true).build());
        let go = gtk::Button::with_label(ok);
        go.add_css_class("suggested-action");
        b.append(&go);
        dlg.set_child(Some(&b));
        let done = Rc::new(done);
        let choose = {
            let (g, d, l) = (Rc::downgrade(self), dlg.clone(), list.clone());
            Rc::new(move || {
                let (Some(g), Some(r)) = (g.upgrade(), l.selected_row()) else { return };
                let Some(f) = r.widget_name().parse::<usize>().ok().and_then(|i| folders.get(i)).cloned() else { return };
                d.close();
                done(&g, f);
            })
        };
        let c = choose.clone();
        list.connect_row_activated(move |_, _| c());
        go.connect_clicked(move |_| choose());
        filter.connect_activate({
            let l = list.clone();
            move |_| {
                if let Some(r) = l.selected_row() {
                    r.activate();
                }
            }
        });
        list.select_row(list.row_at_index(0).as_ref());
        dlg.present();
        filter.grab_focus();
    }

    fn go_folder_dialog(self: &Rc<Self>) {
        self.pick_folder("Go to Folder", "Go", |_| true, |g, f| {
            g.folders.select_folder(f.id);
        });
    }

    pub(super) fn move_dialog(self: &Rc<Self>) { self.transfer_dialog(true); }

    fn copy_dialog(self: &Rc<Self>) { self.transfer_dialog(false); }

    fn transfer_dialog(self: &Rc<Self>, moving: bool) {
        self.with_selection(self.selected_ids(false), None, move |g, selection| {
            let verb = if moving { "Move" } else { "Copy" };
            let n = selection.messages.len();
            let title = format!("{verb} {n} message{}", if n == 1 { "" } else { "s" });
            let folders: std::collections::HashSet<_> = selection.messages.iter().map(|m| m.1).collect();
            let sources: std::collections::HashSet<_> = folders.iter().map(|id| g.account_of(*id)).collect();
            let include = |f: &store::Folder| {
                (g.cfg().local.iter().any(|l| l.name == f.account) || (sources.len() == 1 && sources.contains(&Some(f.account.clone()))))
                    && !(moving && folders.len() == 1 && folders.contains(&f.id))
            };
            let selection = RefCell::new(Some(selection));
            g.pick_folder(&title, verb, include, move |g, f| {
                if let Some(selection) = selection.take() { g.transfer_selection(selection, f, moving); }
            });
        });
    }

    pub(super) fn transfer_to(self: &Rc<Self>, ids: Vec<i64>, f: store::Folder, moving: bool) {
        self.with_selection(ids, None, move |g, selection| g.transfer_selection(selection, f, moving));
    }

    fn transfer_selection(self: &Rc<Self>, mut selection: crate::bulk::Selection, f: store::Folder, moving: bool) {
        let archive = self.cfg().local.iter().find(|l| l.name == f.account).cloned();
        if moving { selection.messages.retain(|m| m.1 != f.id); }
        let rows = &selection.messages;
        if rows.is_empty() { return; }
        let within_account = rows.iter().all(|m| self.account_of(m.1).as_deref() == Some(&f.account));
        if !within_account && archive.is_none() {
            return self.set_status("Choose a folder in the source account or a local Maildir", true);
        }
        if moving && within_account {
            moved(self, &f.account, &f.name);
            let target = thurn_core::actions::Target::Folder(f.name);
            if rows.len() > crate::bulk::BATCH {
                return self.start_batches(selection, crate::bulk::Change::Move(target));
            }
            return match crate::bulk::checked_rows(&self.store, rows) {
                Ok(rows) => self.act_on(rows, target),
                Err(e) => self.set_status(&format!("{e:#}"), true),
            };
        }

        let (verb, past) = if moving { ("Moving", "Moved") } else { ("Copying", "Copied") };
        self.set_status(&format!("{verb} {} to {} — {}…", rows.len(), f.name, self.account_label(&f.account)), false);
        let (paths, dest) = (self.paths.clone(), f.clone());
        let source = self.cfg().account(&f.account).ok().cloned();
        let total = rows.len();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut count = 0;
            let result = thurn_core::send::block_on(async {
                let store = store::Store::open(&paths)?;
                for batch in selection.messages.chunks(crate::bulk::BATCH) {
                    for row in crate::bulk::checked_rows(&store, batch)? {
                        if let Some(archive) = &archive {
                            thurn_core::actions::archive::ArchiveTransfer {
                                paths: &paths, store: &store, destination: &dest, archive, moving,
                            }.transfer(&row).await?;
                        } else {
                            let account = source.as_ref().ok_or_else(|| anyhow::anyhow!("Source account unavailable"))?;
                            thurn_core::actions::complete(account, &paths, row.id).await?;
                            let raw = store.load_body(row.id)?.ok_or_else(|| anyhow::anyhow!("Message content is unavailable"))?;
                            store.copy_local(&dest.account, &dest.name, &raw, row.flags)?;
                        }
                        count += 1;
                    }
                }
                Ok::<(), anyhow::Error>(())
            });
            let _ = tx.send((count, result.map_err(|e| format!("{e:#}"))));
        });
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(std::time::Duration::from_millis(150), move || {
            let Some(g) = weak.upgrade() else { return glib::ControlFlow::Break };
            match rx.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                Err(_) => g.set_status("The transfer was interrupted", true),
                Ok((count, result)) => {
                    g.engine.sync_account(&f.account);
                    g.refresh_rows();
                    let status = format!("{past} {count} of {total} to {} — {}", f.name, g.account_label(&f.account));
                    match result {
                        Ok(()) => {
                            if moving { moved(&g, &f.account, &f.name); }
                            g.set_status(&status, false);
                        }
                        Err(e) => g.set_status(&format!("{status}. {e}"), true),
                    }
                }
            }
            glib::ControlFlow::Break
        });
    }

    /// Open an external .eml without importing it.
    fn open_file_dialog(self: &Rc<Self>) {
        let filter = gtk::FileFilter::new();
        filter.add_pattern("*.eml");
        filter.add_mime_type("message/rfc822");
        filter.set_name(Some("Messages (.eml)"));
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        let w = Rc::downgrade(self);
        gtk::FileDialog::builder().title("Open Message File").filters(&filters).modal(true).build().open(Some(&self.window), gio::Cancellable::NONE, move |r| {
            if let (Some(g), Ok(f)) = (w.upgrade(), r)
                && let Some(p) = f.path()
            {
                g.open_eml(&p);
            }
        });
    }

    /// File → Save Attachments…: every attachment of the message, into a folder.
    fn save_all_attachments(self: &Rc<Self>) {
        let Some(row) = self.list.selected() else { return };
        let Some(raw) = self.message_bytes(row.id, false) else { return };
        let items = thurn_core::attachments::list(&raw);
        if items.is_empty() {
            return self.set_status("this message has no attachments", false);
        }
        if items.iter().any(|a| a.on_server) {
            self.message_bytes(row.id, true);
            return;
        }
        let g = self.clone();
        glib::spawn_future_local(async move {
            let dialog = gtk::FileDialog::builder().title("Save Attachments Into").modal(true).build();
            let Ok(dir) = dialog.select_folder_future(Some(&g.window)).await else { return };
            let Some(dir) = dir.path() else { return };
            let selection = format!("all {} attachments from this message", items.len());
            let Some(raw) = g.confirm_attachment_access(raw, g.window.upcast_ref(), &selection, "Save").await else { return };
            let mut saved = 0;
            for a in &items {
                let Some(bytes) = thurn_core::attachments::bytes(&raw, a.index) else { continue };
                // Choose a numbered filename when the destination already exists.
                let safe = a.name.replace(['/', '\\'], "_");
                let mut path = dir.join(&safe);
                let mut n = 2;
                while path.exists() {
                    let p = std::path::Path::new(&safe);
                    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
                    path = dir.join(format!("{stem} ({n}){ext}"));
                    n += 1;
                }
                match std::fs::write(&path, bytes) {
                    Ok(()) => saved += 1,
                    Err(e) => return g.set_status(&format!("{}: {e}", path.display()), true),
                }
            }
            g.set_status(&format!("saved {saved} attachment{} in {}", if saved == 1 { "" } else { "s" }, dir.display()), false);
        });
    }

    fn export_pdf(self: &Rc<Self>) {
        let Some(row) = self.list.selected() else { return };
        let name = format!("{}.pdf", row.subject.chars().map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' { c } else { '_' }).collect::<String>().trim());
        let w = Rc::downgrade(self);
        gtk::FileDialog::builder().title("Export as PDF").initial_name(&name).modal(true).build().save(Some(&self.window), gio::Cancellable::NONE, move |r| {
            if let (Some(g), Ok(f)) = (w.upgrade(), r)
                && let Some(p) = f.path()
            {
                g.print(Some(p));
            }
        });
    }

    /// Folder → New Saved Search…: a search (the one typed, to start) and a name.
    fn new_saved_search(self: &Rc<Self>) {
        let typed = self.search.text().trim().to_string();
        let w = Rc::downgrade(self);
        crate::extra::ask_text(self.window.upcast_ref(), "New Saved Search", "Search (from: subject: is:unread …):", &typed, "Next", move |q| {
            let Some(g) = w.upgrade() else { return };
            if q.trim().is_empty() {
                return;
            }
            let w2 = Rc::downgrade(&g);
            crate::extra::ask_text(g.window.upcast_ref(), "New Saved Search", &format!("A name for “{q}”:"), "", "Save", move |name| {
                let Some(g) = w2.upgrade() else { return };
                match thurn_core::accounts::add_search(&g.paths.config_file, &name, &q) {
                    Ok(c) => {
                        *g.searches.borrow_mut() = c.searches;
                        g.fill_saved_searches();
                        g.set_status(&format!("saved the search “{name}”"), false);
                    }
                    Err(e) => g.set_status(&format!("{e:#}"), true),
                }
            });
        });
    }

    /// Folder → Rebuild Search Index: the folder's messages read again.
    fn reindex_folder(self: &Rc<Self>) {
        let Some(f) = self.command_folder() else { return self.set_status("choose a folder first", false) };
        self.set_status(&format!("rebuilding the search index of {}…", f.name), false);
        let (paths, fid, name) = (self.paths.clone(), f.id, f.name.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(store::Store::open(&paths).and_then(|s| s.reindex_folder(fid)).map_err(|e| format!("{e:#}")));
        });
        let w = Rc::downgrade(self);
        glib::timeout_add_local(std::time::Duration::from_millis(200), move || match rx.try_recv() {
            Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            r => {
                if let (Some(g), Ok(r)) = (w.upgrade(), r) {
                    match r {
                        Ok(n) => g.set_status(&format!("{name}: {n} messages indexed again"), false),
                        Err(e) => g.set_status(&e, true),
                    }
                }
                glib::ControlFlow::Break
            }
        });
    }

    /// Open a disabled sender rule in Settings for review.
    fn rule_from_message(self: &Rc<Self>) {
        let Some(row) = self.list.selected() else { return };
        let raw = self.store.load_body(row.id).ok().flatten().or_else(|| self.files.borrow().get(&row.id).map(|bytes|bytes.as_ref().clone()));
        let from = raw
            .as_deref()
            .and_then(|r| mail_parser::MessageParser::default().parse_headers(r))
            .and_then(|m| m.from().and_then(|a| a.first()).and_then(|a| a.address()).map(str::to_string))
            .unwrap_or_default();
        let account = self.account_of(row.folder_id);
        let rule = thurn_core::config::Rule {
            name: if from.is_empty() { "New rule".into() } else { format!("From {from}") },
            when: if from.is_empty() { format!("subject:\"{}\"", row.subject.replace('"', "")) } else { format!("from:{from}") },
            account,
            ..Default::default()
        };
        settings::Settings::open_rules(self, Some(rule));
    }

    fn apply_rules(self: &Rc<Self>, ids: Vec<i64>, what: &str) {
        if ids.is_empty() {
            return;
        }
        self.set_status(&format!("Running rules on {what}…"), false);
        let paths = self.paths.clone();
        // Limit the result queue as well as the inputs, even if every rule matches.
        enum Progress { Lines(Vec<String>), Done(anyhow::Result<()>) }
        let (tx, rx) = std::sync::mpsc::sync_channel(2);
        std::thread::spawn(move || {
            let result = (|| -> anyhow::Result<()> {
                let cfg = thurn_core::config::Config::load(&paths.config_file)?;
                let store = store::Store::open_reader(&paths)?;
                let folders: std::collections::HashMap<_, _> = store.folders()?.into_iter().map(|f| (f.id, f.account)).collect();
                let mut by = std::collections::BTreeMap::new();
                for batch in ids.chunks(crate::bulk::BATCH) {
                    for (&id, meta) in batch.iter().zip(store.selection_meta(batch, None)?) {
                        if let Some(name) = folders.get(&meta.folder) {
                            by.entry(name).or_insert_with(Vec::new).push(id);
                        }
                    }
                }
                drop(ids);
                for (name, ids) in by {
                    let Some(acct) = cfg.accounts.iter().find(|a| a.name == *name) else { continue };
                    thurn_core::send::block_on(thurn_core::rules::run_batches(&cfg, acct, &paths, ids, |lines| {
                        let mut lines = lines.into_iter().map(|line| format!("{}: {line}", acct.label()));
                        while lines.len() > 0 {
                            let batch = lines.by_ref().take(crate::bulk::BATCH).collect();
                            anyhow::ensure!(tx.send(Progress::Lines(batch)).is_ok(), "Activity window closed");
                        }
                        Ok(())
                    }))?;
                }
                Ok(())
            })();
            let _ = tx.send(Progress::Done(result));
        });
        let w = Rc::downgrade(self);
        let mut n = 0;
        glib::timeout_add_local(std::time::Duration::from_millis(25), move || {
            let Some(g) = w.upgrade() else { return glib::ControlFlow::Break };
            match rx.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                Err(_) => g.set_status("The rules worker stopped", true),
                Ok(Progress::Lines(lines)) => {
                    n += lines.len();
                    for line in lines { g.record_activity(&format!("rule {line}"), false); }
                    return glib::ControlFlow::Continue;
                }
                Ok(Progress::Done(Ok(()))) if n == 0 => g.set_status("No rule matched", false),
                Ok(Progress::Done(Ok(()))) => g.set_status(&format!("Rules ran {n} actions. See Activity for details."), false),
                Ok(Progress::Done(Err(e))) => g.set_status(&format!("{e:#}"), true),
            }
            g.reload_rows();
            glib::ControlFlow::Break
        });
    }

    /// Encrypt settings and credentials together with the export passphrase.
    fn export_accounts(self: &Rc<Self>) {
        let w = Rc::downgrade(self);
        gtk::FileDialog::builder().title("Export Accounts").initial_name("thurn-accounts.age").modal(true).build().save(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let (Some(g), Ok(f)) = (w.upgrade(), r) else { return };
            let Some(path) = f.path() else { return };
            let w2 = Rc::downgrade(&g);
            passphrase(g.window.upcast_ref(), "Export Accounts", "A passphrase for the file (you need it to import it):", true, move |pass| {
                let Some(g) = w2.upgrade() else { return };
                match thurn_core::accounts::export(&g.paths, &path, &pass) {
                    Ok(n) => g.set_status(&format!("exported {n} account{} to {}", if n == 1 { "" } else { "s" }, path.display()), false),
                    Err(e) => g.set_status(&format!("{e:#}"), true),
                }
            });
        });
    }

    /// Tools → Import Accounts…: replaces the settings (a .bak copy is kept).
    fn import_accounts(self: &Rc<Self>) {
        let w = Rc::downgrade(self);
        gtk::FileDialog::builder().title("Import Accounts").modal(true).build().open(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let (Some(g), Ok(f)) = (w.upgrade(), r) else { return };
            let Some(path) = f.path() else { return };
            let w2 = Rc::downgrade(&g);
            passphrase(g.window.upcast_ref(), "Import Accounts", "The file's passphrase:", false, move |pass| {
                let Some(g) = w2.upgrade() else { return };
                let (w3, path2) = (Rc::downgrade(&g), path.clone());
                crate::extra::confirm(
                    g.window.upcast_ref(),
                    "Replace your settings with the imported ones?",
                    "Your accounts, signatures and rules are replaced by the file's (config.toml is kept as config.toml.bak). thurn restarts.",
                    "Import",
                    move || {
                        let Some(g) = w3.upgrade() else { return };
                        match thurn_core::accounts::import(&g.paths, &path2, &pass, true) {
                            Ok((_, warnings)) if warnings.is_empty() => g.restart(),
                            Ok((_, warnings)) => {
                                let w2 = Rc::downgrade(&g);
                                gtk::AlertDialog::builder()
                                    .message("Some sign-ins were skipped")
                                    .detail(warnings.join("\n"))
                                    .buttons(["Restart"])
                                    .build()
                                    .choose(Some(&g.window), gio::Cancellable::NONE, move |_| {
                                        if let Some(g) = w2.upgrade() {
                                            g.restart();
                                        }
                                    });
                            }
                            Err(e) => g.set_status(&format!("{e:#}"), true),
                        }
                    },
                );
            });
        });
    }

    /// Warn at startup about credentials stored unencrypted unless the warning is disabled.
    pub(crate) fn warn_plain_passwords(self: &Rc<Self>) {
        let cfg = thurn_core::config::Config::load(&self.paths.config_file).unwrap_or_else(|_| self.cfg().as_ref().clone());
        let plain = cfg.plain_passwords();
        if plain.is_empty() || !cfg.security.warn_plain_passwords() || (!thurn_core::secrets::enabled() && std::env::var_os("THURN_SHOT_PLAIN").is_none()) {
            return;
        }
        let keyring = thurn_core::secrets::available();
        let n = plain.len();
        let ask = gtk::AlertDialog::builder()
            .message(if n == 1 { "Unencrypted credential in config.toml" } else { "Unencrypted credentials in config.toml" })
            .detail(format!(
                "{}\n\nAnyone with a copy of config.toml can read these credentials.{}",
                plain.join("\n"),
                if keyring { "" } else { " No keyring is available." }
            ))
            .buttons(if keyring { vec!["Don't Warn Again", "Later", if thurn_core::secrets::using_vault() { "Move to Vault" } else { "Move to the Keyring" }] } else { vec!["Don't Warn Again", "Later"] })
            .cancel_button(1)
            .default_button(if keyring { 2 } else { 1 })
            .build();
        let w = Rc::downgrade(self);
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let Some(g) = w.upgrade() else { return };
            match r {
                Ok(0) => match thurn_core::accounts::update(&g.paths.config_file, "", &[(vec!["security", "warn_plain_passwords"], thurn_core::accounts::Value::Bool(false))]) {
                    Ok(_) => g.set_status("no more warnings about credentials in config.toml (Settings → General → Passwords turns them back on)", false),
                    Err(e) => g.set_status(&format!("{e:#}"), true),
                },
                Ok(2) => match thurn_core::accounts::move_passwords_to_keyring(&g.paths.config_file) {
                    Ok(moved) => g.set_status(&format!("Stored securely: {}", moved.join(", ")), false),
                    Err(e) => g.set_status(&format!("not moved: {e:#}"), true),
                },
                _ => {}
            }
        });
    }

    /// Probe account servers sequentially and report progress per connection.
    pub(crate) fn connection_doctor(self: &Rc<Self>) {
        let window = gtk::Window::builder().title("Connection Doctor — thurn").default_width(820).default_height(480).transient_for(&self.window).build();
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        let status = gtk::Label::builder().xalign(0.0).hexpand(true).css_classes(["dim"]).build();
        let start = gtk::Button::with_label("Start");
        start.add_css_class("suggested-action");
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bar.append(&status);
        bar.append(&start);
        let b = gtk::Box::new(gtk::Orientation::Vertical, 8);
        margins(&b, 10);
        b.append(&gtk::ScrolledWindow::builder().child(&list).vexpand(true).build());
        b.append(&bar);
        window.set_child(Some(&b));
        type Line = (gtk::Label, gtk::Label, gtk::Label);
        let lines: Rc<RefCell<Vec<Line>>> = Default::default();
        let fill = {
            let (list, lines, status, w) = (list.clone(), lines.clone(), status.clone(), Rc::downgrade(self));
            move || -> usize {
                let Some(g) = w.upgrade() else { return 0 };
                while let Some(c) = list.first_child() {
                    list.remove(&c);
                }
                let cfg = thurn_core::config::Config::load(&g.paths.config_file).unwrap_or_else(|_| g.cfg().as_ref().clone());
                let plan = thurn_core::accounts::doctor_plan(&cfg);
                let mut v = vec![];
                for step in &plan {
                    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                    row.set_margin_top(4);
                    row.set_margin_bottom(4);
                    let mark = gtk::Label::builder().label("·").width_chars(2).valign(gtk::Align::Start).css_classes(["dim"]).build();
                    row.append(&mark);
                    row.append(&gtk::Label::builder().label(cfg.account_label(&step.account)).width_chars(14).xalign(0.0).valign(gtk::Align::Start).ellipsize(gtk::pango::EllipsizeMode::End).build());
                    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
                    text.set_hexpand(true);
                    let what = gtk::Label::builder().label(&step.what).xalign(0.0).wrap(true).build();
                    let detail = gtk::Label::builder().label("Pending").xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).selectable(true).css_classes(["dim", "caption"]).build();
                    text.append(&what);
                    text.append(&detail);
                    row.append(&text);
                    list.append(&row);
                    v.push((mark, what, detail));
                }
                *lines.borrow_mut() = v;
                status.set_text(&if plan.is_empty() { "no accounts to check".to_string() } else { format!("{} checks ready", plan.len()) });
                plan.len()
            }
        };
        let n = fill();
        start.set_sensitive(n > 0);
        enum Ev {
            Start(usize),
            Done(usize, thurn_core::accounts::Check),
        }
        let (w, start2, status2, lines2) = (Rc::downgrade(self), start.clone(), status.clone(), lines.clone());
        start.connect_clicked(move |_| {
            let Some(g) = w.upgrade() else { return };
            if fill() == 0 {
                return;
            }
            start2.set_sensitive(false);
            start2.set_label("Checking…");
            let paths = g.paths.clone();
            let cfg = thurn_core::config::Config::load(&paths.config_file).unwrap_or_else(|_| g.cfg().as_ref().clone());
            let (tx, rx) = std::sync::mpsc::channel::<Ev>();
            std::thread::spawn(move || {
                for (i, step) in thurn_core::accounts::doctor_plan(&cfg).iter().enumerate() {
                    let _ = tx.send(Ev::Start(i));
                    let c = thurn_core::send::block_on(step.run(&paths));
                    let _ = tx.send(Ev::Done(i, c));
                }
            });
            let (start3, status3, lines3) = (start2.clone(), status2.clone(), lines2.clone());
            let (mut done, mut bad) = (0, 0);
            glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
                loop {
                    match rx.try_recv() {
                        Ok(Ev::Start(i)) => {
                            if let Some((mark, _, detail)) = lines3.borrow().get(i) {
                                mark.set_label("…");
                                detail.set_text("connecting…");
                                detail.remove_css_class("error");
                            }
                            status3.set_text(&format!("checking {} of {}…", i + 1, lines3.borrow().len()));
                        }
                        Ok(Ev::Done(i, c)) => {
                            done += 1;
                            if let Some((mark, what, detail)) = lines3.borrow().get(i) {
                                let ok = c.result.is_ok();
                                mark.set_label(if ok { "✓" } else { "✗" });
                                mark.remove_css_class("dim");
                                mark.add_css_class(if ok { "verified" } else { "error" });
                                what.set_text(&format!("{}  ·  {} ms", c.what, c.millis));
                                match &c.result {
                                    Ok(t) => detail.set_text(t),
                                    Err(e) => {
                                        bad += 1;
                                        detail.set_text(e);
                                        detail.add_css_class("error");
                                    }
                                }
                            }
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                    }
                }
                start3.set_sensitive(true);
                start3.set_label("Start Again");
                status3.set_text(&if bad == 0 { format!("All {done} checks passed") } else { format!("{bad} of {done} checks failed") });
                glib::ControlFlow::Break
            });
        });
        window.present();
    }
}

/// A passphrase (twice when making one).
fn passphrase(parent: &gtk::Window, title: &str, label: &str, twice: bool, done: impl Fn(String) + 'static) {
    let dlg = gtk::Window::builder().title(title).transient_for(parent).modal(true).default_width(420).resizable(false).build();
    let b = gtk::Box::new(gtk::Orientation::Vertical, 8);
    margins(&b, 12);
    b.append(&gtk::Label::builder().label(label).xalign(0.0).wrap(true).build());
    let one = gtk::PasswordEntry::builder().show_peek_icon(true).build();
    let two = gtk::PasswordEntry::builder().show_peek_icon(true).placeholder_text("again").visible(twice).build();
    let note = gtk::Label::builder().xalign(0.0).css_classes(["error"]).build();
    b.append(&one);
    b.append(&two);
    b.append(&note);
    let ok = gtk::Button::with_label("OK");
    ok.add_css_class("suggested-action");
    ok.set_halign(gtk::Align::End);
    b.append(&ok);
    dlg.set_child(Some(&b));
    let go = {
        let (d, one, two, note) = (dlg.clone(), one.clone(), two.clone(), note.clone());
        Rc::new(move || {
            let p = one.text().to_string();
            if p.len() < 8 {
                return note.set_text("Enter at least 8 characters");
            }
            if twice && two.text() != p {
                return note.set_text("The passphrases do not match");
            }
            d.close();
            done(p);
        })
    };
    let g = go.clone();
    ok.connect_clicked(move |_| g());
    let g = go.clone();
    one.connect_activate(move |_| g());
    two.connect_activate(move |_| go());
    dlg.present();
}

fn shortcuts_window(parent: &gtk::ApplicationWindow) {
    const KEYS: &[(&str, &[(&str, &str)])] = &[
        (
            "Messages",
            &[
                ("Ctrl+N", "New message"),
                ("Ctrl+R / Ctrl+Shift+R", "Reply / Reply all"),
                ("Ctrl+Shift+L", "Reply to list"),
                ("Ctrl+L", "Forward"),
                ("Ctrl+E", "Edit as new / Send again"),
                ("A", "Archive"),
                ("Delete", "Move to Trash"),
                ("J", "Move to Spam"),
                ("M  or  Ctrl+M", "Read / unread"),
                ("S  or  Ctrl+J", "Flag"),
                ("K", "Mute thread"),
                ("1 … 9, 0", "Apply a tag (1–9) or clear all tags (0)"),
                ("Ctrl+Shift+M", "Move to…"),
                ("Ctrl+Alt+M", "Move again"),
                ("Ctrl+Z", "Undo"),
            ],
        ),
        (
            "Navigation",
            &[
                ("N / P", "Next / previous unread"),
                ("F / B  or  ] / [", "Next / previous message"),
                ("Alt+Left / Alt+Right", "Back / forward"),
                ("Ctrl+[ / Ctrl+]", "Previous / next folder"),
                ("Ctrl+K", "Search messages"),
                ("Ctrl+F, Ctrl+G", "Find in the message, find again"),
            ],
        ),
        (
            "Windows",
            &[
                ("Ctrl+O", "Open a message file"),
                ("Ctrl+W", "Close the window"),
                ("Ctrl+S / Ctrl+P", "Save as / print"),
                ("Ctrl+U", "Message source"),
                ("Ctrl+Shift+B", "Address book"),
                ("Ctrl+Shift+C", "Calendar"),
                ("Ctrl+I / Ctrl+D", "New event / new task"),
                ("Ctrl+,", "Settings"),
                ("F5", "Get new messages"),
                ("Ctrl+Shift+V", "Paste as a quotation while composing"),
                ("Ctrl+Q", "Quit"),
            ],
        ),
    ];
    let w = gtk::Window::builder().title("Keyboard Shortcuts — thurn").default_width(560).default_height(640).transient_for(parent).build();
    let b = gtk::Box::new(gtk::Orientation::Vertical, 6);
    margins(&b, 14);
    let grid = gtk::Grid::builder().row_spacing(3).column_spacing(18).build();
    let mut row = 0;
    for (title, keys) in KEYS {
        grid.attach(&gtk::Label::builder().label(*title).xalign(0.0).css_classes(["heading"]).margin_top(if row == 0 { 0 } else { 10 }).build(), 0, row, 2, 1);
        row += 1;
        for (k, what) in keys.iter() {
            grid.attach(&gtk::Label::builder().label(*k).xalign(0.0).css_classes(["monospace"]).build(), 0, row, 1, 1);
            grid.attach(&gtk::Label::builder().label(*what).xalign(0.0).build(), 1, row, 1, 1);
            row += 1;
        }
    }
    #[cfg(target_os = "macos")]
    b.append(&gtk::Label::new(Some("Command also works for Ctrl shortcuts except Ctrl+M.")));
    b.append(&grid);
    w.set_child(Some(&gtk::ScrolledWindow::builder().child(&b).build()));
    w.present();
}

fn about(parent: &gtk::ApplicationWindow) {
    let dialog = gtk::AboutDialog::builder()
        .transient_for(parent)
        .modal(true)
        .program_name("Thurn")
        .version(thurn_core::build::VERSION)
        .system_information(format!(
            "Commit\t{}\nTag\t{}\nBranch\t{}\nBuilt\t{}",
            thurn_core::build::HASH,
            thurn_core::build::TAG,
            thurn_core::build::BRANCH,
            thurn_core::build::DATE
        ))
        .license_type(gtk::License::Gpl30)
        .build();
    // GtkAboutDialog supports one website. Keep its pages intact above a shared link footer.
    let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
    if let Some(pages) = dialog.child() {
        dialog.set_child(gtk::Widget::NONE);
        body.append(&pages);
    }
    body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    let links = gtk::Label::builder().justify(gtk::Justification::Center)
        .margin_top(12).margin_bottom(12).margin_start(12).margin_end(12).build();
    links.set_markup(&format!(
        "<a href=\"https://www.6l6.us/thurn/\">Thurn Homepage</a>  ·  <a href=\"{}\">Source Code</a>\n\
         <a href=\"{}\">Privacy Statement</a>  ·  <a href=\"https://www.6l6.us/thurn/terms/\">Terms of Service</a>",
        env!("CARGO_PKG_REPOSITORY"), crate::PRIVACY_URL,
    ));
    body.append(&links);
    dialog.set_child(Some(&body));
    // The app bundle and uninstalled builds have no desktop icon theme entry.
    let svg = glib::Bytes::from_static(include_bytes!("../../../packaging/dev.thurn.Mail.svg"));
    let stream = gio::MemoryInputStream::from_bytes(&svg);
    let size = 128 * parent.scale_factor();
    match gtk::gdk_pixbuf::Pixbuf::from_stream_at_scale(&stream, size, size, true, gio::Cancellable::NONE) {
        Ok(icon) => dialog.set_logo(Some(&gtk::gdk::Texture::for_pixbuf(&icon))),
        Err(_) => dialog.set_logo_icon_name(Some("dev.thurn.Mail")),
    }
    dialog.present();
}

/// Records a move (for Move Again).
pub(crate) fn moved(g: &Gui, account: &str, folder: &str) {
    *g.menu_state.last_move.borrow_mut() = Some((account.to_string(), folder.to_string()));
}

fn margins(w: &impl IsA<gtk::Widget>, n: i32) {
    w.set_margin_start(n);
    w.set_margin_end(n);
    w.set_margin_top(n);
    w.set_margin_bottom(n);
}
