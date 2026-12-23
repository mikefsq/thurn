use super::*;

pub(crate) const COLUMNS: &[(&str, &str)] = &[
    ("account", "Account"),
    ("account-color", "Account Color"),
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

pub(super) fn column_choices() -> gio::Menu {
    let choices = gio::Menu::new();
    for (key, label) in COLUMNS {
        choices.append(Some(label), Some(&format!("win.col-{key}")));
    }
    choices.append_section(None, &section(&[("Reset Columns", "win.reset-columns")]));
    choices
}

pub(super) fn sort_choices() -> gio::Menu {
    let sort = gio::Menu::new();
    for &(key, label) in COLUMNS.iter().chain([("subject", "Subject")].iter()) {
        if key == "account-color" { continue; }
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
    s.append_submenu(Some("Message List"), &section(&[("Columns", "win.message-list::columns"), ("Multiline", "win.message-list::multiline")]));
    s.append_submenu(Some("Reading Pane"), &section(&[("Right", "win.reading-pane::right"), ("Bottom", "win.reading-pane::bottom"), ("Hidden", "win.reading-pane::hidden")]));
    let lines = gio::Menu::new();
    for n in 0..=5 {
        lines.append(Some(&n.to_string()), Some(&format!("win.preview-lines::{n}")));
    }
    s.append_submenu(Some("Preview Lines"), &lines);
    s.append_submenu(Some("Columns"), &column_choices());
    s.append_submenu(Some("Sort By"), &sort_choices());
    s.append_submenu(Some("Threads"), &menu(&[section(&[("Threaded", "win.threads")]), section(&[("Expand All Threads", "win.threads-expand"), ("Collapse All Threads", "win.threads-collapse")])]));
    v.append_section(None, &s);
    let s = gio::Menu::new();
    s.append_submenu(
        Some("Default Message Format"),
        &section(&[
            (if cfg!(feature = "blitz") { "Clean HTML" } else { "HTML as Text" }, "win.default-body-view::clean"),
            #[cfg(feature = "blitz")]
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
            ("Scheduled Messages…", "win.scheduled"),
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
    message.append_section(None, &section(&[("Create Task from Message…", "win.task-from-message"), ("Create Rule from Message…", "win.rule-from-message"), ("Apply Rules", "win.apply-rules")]));
    bar.append_submenu(Some("_Message"), &message);

    bar.append_submenu(
        Some("_Tools"),
        &menu(&[
            section(&[("Address Book", "win.address-book"), ("Calendar", "win.calendar"), ("Tasks", "win.tasks"), ("Stored Files…", "win.stored-files")]),
            section(&[("Rules…", "win.rules"), ("Run Rules on Folder", "win.run-rules-folder")]),
            section(&[("OpenPGP and S/MIME Keys…", "win.keys")]),
            section(&[("Activity", "win.activity"), ("Connection Doctor", "win.doctor")]),
            section(&[("Export Accounts…", "win.accounts-export"), ("Import Accounts…", "win.accounts-import")]),
            section(&[("Open Log File", "win.open-log")]),
        ]),
    );

    let w = gio::Menu::new();
    #[cfg(target_os = "macos")]
    w.append(Some("Minimize"), Some("app.minimize"));
    w.append_section(None, &section(&[("Message Viewer", "app.main-window"), ("Bring All to Front", "app.front")]));
    WINDOWS.with(|m| w.append_section(None, m));
    bar.append_submenu(Some("_Window"), &w);

    bar.append_submenu(
        Some("_Help"),
        &menu(&[
            section(&[("Keyboard Shortcuts", "win.shortcuts")]),
            section(&[("Copy Redacted Diagnostics", "win.copy-diagnostics"), ("Open Log File", "win.open-log"), ("Open Data Folder", "win.open-data"), ("Connection Doctor", "win.doctor")]),
            section(&[("About Thurn", "win.about")]),
        ]),
    );
    app.set_menubar(Some(&bar));

    for &(action, keys, _) in SHORTCUTS.iter().flat_map(|(_, group)| *group) {
        if action.is_empty() { continue; }
        app.set_accels_for_action(action, &shortcut_keys(keys).iter().map(String::as_str).collect::<Vec<_>>());
    }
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
