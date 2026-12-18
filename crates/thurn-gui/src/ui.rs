#[cfg(has_html_view)]
use crate::html_api::HtmlApi as _;
use super::*;

pub(super) fn tool_button(icon: &str, label: &str, action: &str, tip: &str) -> gtk::Button {
    let b = gtk::Button::new();
    let c = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    c.append(&gtk::Image::from_icon_name(icon));
    c.append(&gtk::Label::new(Some(label)));
    b.set_child(Some(&c));
    b.set_action_name(Some(action));
    b.set_tooltip_text(Some(tip));
    b.add_css_class("flat");
    b
}

pub(super) fn folder_menu(scans: &gio::Menu) -> gio::Menu {
    menus::menu(&[
        menus::section(&[("New Folder…", "win.folder-new"), ("Rename Folder…", "win.folder-rename"), ("Delete Folder…", "win.folder-delete")]),
        menus::section(&[("Mark Folder Read", "win.folder-read"), ("Empty Trash…", "win.empty-trash"), ("Empty Spam…", "win.empty-junk")]),
        scans.clone(),
        menus::section(&[("Subscriptions…", "win.subscriptions")]),
    ])
}

pub(super) fn build_ui(
    app: &gtk::Application,
    screenshot: Option<std::path::PathBuf>,
    demo: Option<std::path::PathBuf>,
    demo_settings: Option<std::path::PathBuf>,
    archive: Option<anyhow::Result<String>>,
    show_mail: bool,
) -> anyhow::Result<()> {
    let Startup { gui, st, provider, sign_in_notices } = new_gui(app)?;
    GUI.with(|g| *g.borrow_mut() = Some(gui.clone()));
    let dev_run = screenshot.is_some() || demo.is_some() || demo_settings.is_some() || std::env::args().any(|a| a.starts_with("--demo"));
    start_services(&gui, provider, dev_run);
    connect_signals(&gui, app, &st);
    let tags = install_actions(&gui, app, &st);
    install_context_menus(&gui, &tags);
    install_find_bar(&gui);
    connect_navigation(&gui);
    menus::install(&gui, app);
    gui.install_lifetime(app);
    gui.wake_at(Instant::now() + Duration::from_millis(100));
    first_run(&gui, archive, show_mail)?;
    for notice in sign_in_notices {
        gui.set_status(&notice, true);
        gui.record_activity(&notice, true);
    }
    #[cfg(feature = "dev-shots")]
    devshots::install(&gui, app, screenshot, demo, demo_settings);
    Ok(())
}

struct Chrome {
    window: gtk::ApplicationWindow,
    folders: folders::FolderPane,
    list: list::MessageList,
    preview: preview::Preview,
    search: gtk::SearchEntry,
    toggles: Vec<(gtk::ToggleButton, &'static str)>,
    status: gtk::Label,
    count: gtk::Label,
    list_spinner: gtk::Spinner,
    folders_paned: gtk::Paned,
    preview_paned: gtk::Paned,
    undo: gtk::Button,
    undo_act: gtk::Button,
    saved_btn: gtk::MenuButton,
    #[cfg(target_os = "macos")]
    menubar: gtk::PopoverMenuBar,
}

fn build_chrome(app: &gtk::Application, st: &UiState, connectivity: &connectivity::Connectivity) -> Chrome {
    let window = gtk::ApplicationWindow::builder().application(app).title("thurn").default_width(1280).default_height(860).build();
    if let Some((w, h)) = st.size {
        window.set_default_size(w, h);
    }
    // Use a window-owned menu bar so outside clicks can dismiss its menus.
    window.set_show_menubar(false);

    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    toolbar.add_css_class("toolbar");
    for (icon, label, action, tip) in [
        ("mail-send-receive-symbolic", "Get Messages", "win.sync", "Check all accounts now (F5)"),
        ("mail-message-new-symbolic", "Write", "win.compose", "New message (Ctrl+N)"),
    ] {
        toolbar.append(&tool_button(icon, label, action, tip));
    }
    toolbar.append(&gtk::Separator::new(gtk::Orientation::Vertical));
    for (icon, label, action, tip) in [
        ("mail-reply-sender-symbolic", "Reply", "win.reply", "Ctrl+R"),
        ("mail-reply-all-symbolic", "Reply All", "win.reply-all", "Ctrl+Shift+R"),
        ("mail-forward-symbolic", "Forward", "win.forward", "Ctrl+L"),
    ] {
        toolbar.append(&tool_button(icon, label, action, tip));
    }
    toolbar.append(&gtk::Separator::new(gtk::Orientation::Vertical));
    for (icon, label, action, tip) in [
        ("folder-documents-symbolic", "Archive", "win.archive", "Ctrl+E"),
        ("mail-mark-junk-symbolic", "Spam", "win.junk", "Move to the Spam folder"),
        ("user-trash-symbolic", "Delete", "win.delete", "Delete"),
    ] {
        toolbar.append(&tool_button(icon, label, action, tip));
    }

    let search = gtk::SearchEntry::builder()
        .placeholder_text("Search messages")
        .tooltip_text("Example: from:alex has:attachment. To search other folders, use in:Archive or account:work.")
        .hexpand(true)
        .build();
    let searchbar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    searchbar.add_css_class("searchbar");
    let saved_btn = gtk::MenuButton::builder().label("★").tooltip_text("Saved searches").build();
    searchbar.append(&saved_btn);
    searchbar.append(&search);
    let mut toggles = vec![];
    for (label, term, tip) in [
        ("Unread", "is:unread", "Only unread messages"),
        ("Flagged", "is:flagged", "Only flagged messages"),
        ("📎", "has:attachment", "Only messages with attachments"),
        ("⚠", "is:suspicious", "Only messages the checks found suspicious"),
    ] {
        let t = gtk::ToggleButton::with_label(label);
        t.set_tooltip_text(Some(tip));
        searchbar.append(&t);
        toggles.push((t, term));
    }

    let folders = folders::FolderPane::new();
    folders.account_order.replace(st.account_order.clone());
    let list = list::MessageList::new();
    for (k, w) in &st.widths {
        if *w < 0 {
            continue;  // Replace the legacy stretch width with the default column width.
        }
        if let Some(c) = list.column(k) {
            c.set_fixed_width(*w);
        }
    }
    for (i, k) in st.order.iter().enumerate() {
        if let Some(c) = list.column(k) {
            list.view.insert_column(i as u32, c);
        }
    }
    let sort_col = st.sort.as_ref().and_then(|(k, _)| list.column(k)).cloned().or_else(|| list.column("date").cloned());
    let asc = st.sort.as_ref().is_some_and(|(_, a)| *a);
    list.view.sort_by_column(sort_col.as_ref(), if asc { gtk::SortType::Ascending } else { gtk::SortType::Descending });
    list.sort_changed();
    let preview = preview::Preview::new();

    let list_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    list_box.append(&searchbar);
    list_box.append(&list.scroller());
    let folder_scroll = gtk::ScrolledWindow::builder()
        .child(&folders.view)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build();
    let preview_paned = gtk::Paned::builder().orientation(gtk::Orientation::Vertical).start_child(&list_box).end_child(&preview.root).build();
    preview_paned.set_position(st.preview_pane.unwrap_or(330));
    preview_paned.set_wide_handle(true);
    let folders_paned = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .start_child(&folder_scroll)
        .end_child(&preview_paned)
        .resize_start_child(false)
        .build();
    folders_paned.set_position(st.folders_pane.unwrap_or(250));
    folders_paned.set_wide_handle(true);
    let status = gtk::Label::builder().xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build();
    let statusbar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    statusbar.add_css_class("statusbar");
    statusbar.append(&status);
    let undo = gtk::Button::with_label("Undo Send");
    undo.set_visible(false);
    statusbar.append(&undo);
    let undo_act = gtk::Button::with_label("Undo");
    undo_act.set_visible(false);
    undo_act.set_tooltip_text(Some("Restore messages to their original folders (Ctrl+Z)"));
    statusbar.append(&undo_act);

    // Reserve the loading label's space even when only the total is shown.
    let count = gtk::Label::builder()
        .xalign(1.0)
        .width_chars(42)
        .max_width_chars(42)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .css_classes(["dim"])
        .build();
    statusbar.append(&connectivity.indicator);
    statusbar.append(&count);
    let list_spinner = gtk::Spinner::builder().width_request(16).height_request(16).valign(gtk::Align::Center).build();
    statusbar.append(&list_spinner);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let menubar = gtk::PopoverMenuBar::from_model(app.menubar().as_ref());
    marks::color_flags(menubar.upcast_ref());
    #[cfg(target_os = "macos")]
    menubar.set_visible(!st.hide_menu_bar);
    root.append(&menubar);
    {
        let close = gtk::GestureClick::new();
        close.set_button(0);
        close.set_propagation_phase(gtk::PropagationPhase::Capture);
        let (mb, w) = (menubar.downgrade(), window.downgrade());
        close.connect_pressed(move |_, _, x, y| {
            let (Some(mb), Some(w)) = (mb.upgrade(), w.upgrade()) else { return };
            if w.pick(x, y, gtk::PickFlags::DEFAULT).is_some_and(|p| p == mb || p.is_ancestor(&mb)) {
                return;
            }
            close_popovers(mb.upcast_ref());
        });
        window.add_controller(close);
    }
    root.append(&toolbar);
    folders_paned.set_vexpand(true);
    root.append(&folders_paned);
    root.append(&statusbar);
    window.set_child(Some(&root));

    Chrome { window, folders, list, preview, search, toggles, status, count, list_spinner, folders_paned, preview_paned, undo, undo_act, saved_btn,
        #[cfg(target_os = "macos")] menubar }
}

struct Startup {
    gui: Rc<Gui>,
    st: UiState,
    provider: gtk::CssProvider,
    sign_in_notices: Vec<String>,
}

fn new_gui(app: &gtk::Application) -> anyhow::Result<Startup> {
    let paths = Paths::discover()?;
    let cfg = Config::load_for_setup(&paths.config_file)?;
    let sign_in_notices = thurn_core::oauth::migrate(&paths)
        .unwrap_or_else(|e| vec![format!("Could not check saved sign-ins ({e})")]);
    let provider = application_style();
    let account_style = gtk::CssProvider::new();
    account_style.load_from_string(&folders::account_css(&cfg));
    gtk::style_context_add_provider_for_display(&gdk::Display::default().expect("display"), &account_style, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    gtk::style_context_add_provider_for_display(&gdk::Display::default().expect("display"), &provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);

    let (tx, rx) = mpsc::channel();
    let tx = thurn_core::sync::EventSender::notifying(tx, dispatch::wake);
    let store = Store::open(&paths)?;
    #[cfg(unix)]
    thurn_core::store::privacy::upgrade_in_background(&paths);
    let launched = jiff::Timestamp::now().as_second();
    let notified_upto = store.max_message_id()?;
    let synced_inboxes = store.synced_inbox_ids()?;
    let connectivity = connectivity::Connectivity::new();
    let engine = Engine::start_with_network(&cfg, &paths, tx.clone(), false, &store, connectivity.network.clone())?;
    let state_path = paths.data_dir.join("gui-state");
    let st = UiState::load(&state_path);

    let chrome = build_chrome(app, &st, &connectivity);
    #[cfg(target_os = "macos")]
    let menubar = chrome.menubar;
    let Chrome { window, folders, list, preview, search, toggles, status, count, list_spinner, folders_paned, preview_paned, undo, undo_act, saved_btn, .. } = chrome;
    let checks_dirty: std::sync::Arc<std::sync::atomic::AtomicBool> = Default::default();
    let mark_dirty = {
        let dirty = checks_dirty.clone();
        move || {
            if !dirty.swap(true, std::sync::atomic::Ordering::AcqRel) {
                dispatch::wake();
            }
        }
    };
    Store::start_header_backfill(cfg.mail_accounts().map(|a| a.name.clone()).collect(), paths.clone(), mark_dirty.clone());
    let contacts = thurn_core::contacts::Book::default();
    let checks = thurn_core::checks::start_background(contacts.clone(), &paths, mark_dirty);

    let default_view_action = gio::SimpleAction::new_stateful(
        "default-body-view", Some(glib::VariantTy::STRING), &cfg.view.default.as_str().to_variant(),
    );
    let gui = Rc::new_cyclic(|weak| Gui {
        rows: Default::default(),
        folder_state: folders_view::FolderState { collapsed: RefCell::new(st.collapsed.clone()), ..Default::default() },
        send_queue: Default::default(),
        windows: Default::default(),
        account_style,
        calendar_timer: Default::default(),
        reminders: Default::default(),
        timer: Default::default(),
        weak: weak.clone(),
        spam_pending: Default::default(),
        cfg: RefCell::new(Arc::new(cfg)),
        paths,
        store,
        engine: live::LiveSync::new(engine, tx),
        connectivity,
        contact_sync: Default::default(),
        invite_check_due: Cell::new(false),
        calendar_sync: Default::default(),
        rx,
        window: window.clone(),
        #[cfg(target_os = "macos")]
        menubar,
        interface_points: Cell::new(st.interface_points),
        mailbox_override: Cell::new(if st.hidden.iter().any(|k| k == "mailbox") { Some(false) }
            else if st.extra.iter().any(|k| k == "mailbox") { Some(true) } else { None }),
        folders,
        list,
        preview,
        search,
        toggles,
        status,
        count,
        list_spinner,
        folders_paned,
        preview_paned,
        view: Cell::new(View::AllInboxes),
        threaded: Cell::new(st.threads),
        compose_headers: RefCell::new(st.compose_headers.clone()),
        shown: Cell::new(None),
        shown_at: Cell::new(None),
        render_check: Cell::default(),
        original: Cell::new(false),
        default_view_action,
        scroll_lines: Cell::new(0.0),
        message_lines: Cell::new(0.0),
        #[cfg(has_html_view)]
        pane_bg: Cell::new(None),
        #[cfg(has_html_view)]
        theme_timer: Cell::new(None),
        status_at: Cell::new(Instant::now()),
        manual_scan: RefCell::default(),
        activity: RefCell::new(Default::default()),
        menu_state: Default::default(),
        notified_upto: Cell::new(notified_upto),
        launched, synced_inboxes, notification_pending: Cell::new(false),
        #[cfg(unix)]
        badge: badge::Badge::new(app),
        #[cfg(target_os = "linux")]
        tray: Default::default(),
        quitting: Cell::new(false),
        next_file_id: Cell::new(-1),
        files: RefCell::new(Default::default()),
        zoom: Cell::new(st.zoom),
        zoom_css: gtk::CssProvider::new(),
        contacts,
        contacts_generation: Cell::new(0),
        checks, checks_dirty,
        state_path,
        undo,
        undo_act,
        last_act: RefCell::new(None),
        saved_btn,
        restart_requested: Cell::new(false),
        archive_request: RefCell::new(None),
        #[cfg(has_html_view)]
        html: {
            let link = weak.clone();
            let hover = weak.clone();
            let on_link: html_api::OnLink = Rc::new(move |uri, label, x, y| {
                if let Some(g) = link.upgrade() {
                    g.show_link(g.html.widget.upcast_ref(), uri, label, x, y);
                }
            });
            let on_hover: html_api::OnHover = Rc::new(move |uri, label| {
                if let Some(g) = hover.upgrade() {
                    g.hover_link(uri, label);
                }
            });
            html_api::Reader::new(on_link, on_hover)
        },
    });
    Ok(Startup { gui, st, provider, sign_in_notices })
}

fn start_services(gui: &Rc<Gui>, provider: gtk::CssProvider, dev_run: bool) {
    gui.watch_theme(provider);
    gui.watch_network();
    gui.start_contacts_sync();
    gui.start_calendar_sync();
    gui.start_reminders();
    if !dev_run || demo_plain() {
        let g = Rc::downgrade(gui);
        glib::timeout_add_local_once(Duration::from_millis(800), move || {
            if let Some(g) = g.upgrade() {
                g.warn_plain_passwords();
            }
        });
    }
    let (weak, paths, cfg) = (gui.weak.clone(), gui.paths.clone(), gui.cfg());
    glib::spawn_future_local(async move {
        let snapshot = cfg.clone();
        let Ok(Some(notice)) = gio::spawn_blocking(move ||
            profile::timed("gtk_scanner_probe", || thurn_core::filters::Filters::detect(&snapshot, &paths).startup_notice(&snapshot))).await else { return };
        let Some(gui) = weak.upgrade().filter(|g| Arc::ptr_eq(&g.cfg(), &cfg)) else { return };
        gui.set_status(&notice, true);
        gui.record_activity(&notice, true);
        // Only send startup filter notifications to the Unix desktop.
        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(app) = gui.window.application() {
            let n = gio::Notification::new("Mail filters");
            n.set_body(Some(&notice));
            app.send_notification(Some("filter-availability"), &n);
        }
    });
}

fn connect_signals(gui: &Rc<Gui>, app: &gtk::Application, st: &UiState) {
    #[cfg(has_html_view)]
    gui.preview.stack.add_named(&gui.html.widget, Some("html"));
    gui.preview.stack.connect_visible_child_name_notify(|s| log::debug!("message pane shows {:?}", s.visible_child_name()));
    let g = Rc::downgrade(gui);
    gui.undo_act.connect_clicked(move |_| {
        if let Some(g) = g.upgrade() {
            g.undo_last();
        }
    });
    let g = Rc::downgrade(gui);
    gui.undo.connect_clicked(move |_| {
        if let Some(g) = g.upgrade() {
            g.undo_send();
        }
    });
    *gui.list.tags.borrow_mut() = gui.cfg().tags().iter().map(|t| (t.keyword(), t.color.clone(), t.name.clone())).collect();
    let show = gio::SimpleAction::new("show-message", Some(glib::VariantTy::INT64));
    let g = Rc::downgrade(gui);
    show.connect_activate(move |_, v| {
        if let (Some(g), Some(id)) = (g.upgrade(), v.and_then(|v| v.get::<i64>())) {
            g.show_message(id);
        }
    });
    app.add_action(&show);
    #[cfg(has_blitz)]
    gui.html.configure(&gui.cfg().view);
    gui.set_smooth_scrolling(gui.cfg().view.smooth_scrolling);
    gui.scroll_lines.set(gui.cfg().view.list_scroll_lines.unwrap_or(0.0));
    gui.set_message_lines(gui.cfg().view.message_scroll_lines.unwrap_or(0.0));
    text_wheel(gui, &gui.preview.text);
    if let Some(sw) = gui.list.view.ancestor(gtk::ScrolledWindow::static_type()).and_downcast::<gtk::ScrolledWindow>() {
        // Include keyboard, scrollbar and touchpad navigation.
        let weak = Rc::downgrade(gui);
        sw.vadjustment().connect_value_changed(move |_| {
            if let Some(g) = weak.upgrade() { g.engine.browsed(); }
        });
        let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        wheel.set_propagation_phase(gtk::PropagationPhase::Capture);
        let (g, adj) = (Rc::downgrade(gui), sw.vadjustment());
        wheel.connect_scroll(move |c, _, dy| {
            let Some(g) = g.upgrade() else { return glib::Propagation::Proceed };
            let lines = g.scroll_lines.get();
            // Apply wheel overrides only to discrete steps so touchpads retain continuous
            // scrolling.
            if lines <= 0.0 || c.unit() != gdk::ScrollUnit::Wheel || g.list.len() == 0 {
                return glib::Propagation::Proceed;
            }
            let row = adj.upper() / f64::from(g.list.len());  // Rows have a uniform height, so their average gives the wheel step.
            let to = adj.value() + dy * lines * row;
            adj.set_value(to.clamp(adj.lower(), (adj.upper() - adj.page_size()).max(adj.lower())));
            glib::Propagation::Stop
        });
        sw.add_controller(wheel);
    }
    gui.fill_saved_searches();
    gtk::style_context_add_provider_for_display(
        &gdk::Display::default().expect("display"),
        &gui.zoom_css,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
    );
    gui.apply_zoom();
    gui.reload_contacts();

    if let Some((account, name)) = &st.view
        && let Ok(Some(fid)) = gui.store.folder_named(account, name)
    {
        gui.view.set(View::Folder(fid));
    }
    gui.reload_folders();

    // Preserve the open message when a header click reorders the list.
    if let Some(sorter) = gui.list.view.sorter() {
        let g = Rc::downgrade(gui);
        sorter.connect_changed(move |_, _| {
            if let Some(g) = g.upgrade() {
                g.rows.refilling.set(true);
                let previous = g.list.sort_order();
                g.list.sort_changed();
                if previous != g.list.sort_order() {
                    g.rows.active.take();
                    g.plan_folder_warmup();
                }
                if g.rows.load.borrow().is_some() || g.list.is_paged() {
                    g.reload_rows();
                }
                g.rows.refilling.set(false);
                g.show_selected(false);
                g.save_state();
            }
        });
    }

    let g = Rc::downgrade(gui);
    gui.folders.enable_account_drag(move |source, target, after| {
        let Some(g) = g.upgrade() else { return };
        g.folder_state.restoring.set(true);
        let changed = g.folders.move_account(source, target, after);
        g.folder_state.restoring.set(false);
        if changed { g.save_state(); }
    });
    let g = Rc::downgrade(gui);
    gui.folders.selection.connect_selected_notify(move |_| {
        let Some(g) = g.upgrade() else { return };
        if g.folder_state.restoring.get() { return; }
        let Some(node) = g.folders.selected() else { return };
        let view = match node.folder {
            Some(id) => View::Folder(id),
            None if node.key.is_empty() => View::AllInboxes,
            None => return,
        };
        if g.view.get() != view {
            g.view.set(view);
            g.reload_rows();
        }
    });
    let g = Rc::downgrade(gui);
    gui.list.selection.connect_selection_changed(move |_, _, _| {
        if let Some(g) = g.upgrade()
            && !g.rows.refilling.get()
        {
            g.show_selected(false);
        }
    });
    let g = Rc::downgrade(gui);
    gui.search.connect_search_changed(move |_| {
        if let Some(g) = g.upgrade() && !g.folder_state.restoring.get()
            && g.rows.context.borrow().as_ref().is_none_or(|(_, q)| *q != g.query())
        {
            g.reload_rows();
        }
    });
    for (t, _) in &gui.toggles {
        let g = Rc::downgrade(gui);
        t.connect_toggled(move |_| {
            if let Some(g) = g.upgrade() && !g.folder_state.restoring.get() {
                g.reload_rows();
            }
        });
    }
    for (btn, html, original) in [(&gui.preview.text_btn, false, false), (&gui.preview.html_btn, true, false), (&gui.preview.original_btn, true, true)] {
        let g = Rc::downgrade(gui);
        btn.connect_clicked(move |_| {
            let Some(g) = g.upgrade() else { return };
            if let Some((id, _)) = g.shown.get() {
                g.original.set(original);
                g.shown.set(Some((id, if html { thurn_render::Choice::Html } else { thurn_render::Choice::Text })));
                g.show_selected(true);
            }
        });
    }
    let keys = gtk::EventControllerKey::new();
    let g = Rc::downgrade(gui);
    keys.connect_key_pressed(move |_, key, _, _| {
        let Some(g) = g.upgrade() else { return glib::Propagation::Proceed };
        if key == gdk::Key::Delete {
            g.act(thurn_core::actions::Target::Trash);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    gui.list.view.add_controller(keys);

    // Persist column order after GTK reorders the header widgets.
    let g = Rc::downgrade(gui);
    gui.list.view.columns().connect_items_changed(move |_, _, _, _| {
        if let Some(g) = g.upgrade() {
            g.save_state();
        }
    });
}

fn install_actions(gui: &Rc<Gui>, app: &gtk::Application, st: &UiState) -> gio::Menu {
    let window = &gui.window;
    let add = |name: &str, f: GuiAction| add_action(window, gui, name, f);
    add("sync", Box::new(|g| {
        g.engine.check_now(None, None);
        g.set_status(if g.connectivity.network.online() { "Checking for new mail…" } else { "Offline · Mail will sync on reconnect" }, false);
    }));
    add("find", Box::new(|g| {
        g.search.grab_focus();
    }));
    add("find-message", Box::new(|g| g.find_open()));
    add("undo", Box::new(|g| g.undo_last()));
    // Give focused text widgets their own editing commands before dispatching list actions.
    add("edit-undo", Box::new(|g| {
        if !g.edit_focused("text.undo", None) {
            g.undo_last();
        }
    }));
    add("edit-redo", Box::new(|g| {
        g.edit_focused("text.redo", None);
    }));
    add("edit-cut", Box::new(|g| {
        g.edit_focused("clipboard.cut", None);
    }));
    add("edit-copy", Box::new(|g| {
        #[cfg(has_webkit)]
        let web = Some(webkit6::EDITING_COMMAND_COPY.as_str());
        #[cfg(not(has_webkit))]
        let web = None;
        g.edit_focused("clipboard.copy", web);
    }));
    add("edit-paste", Box::new(|g| {
        g.edit_focused("clipboard.paste", None);
    }));
    add("edit-select-all", Box::new(|g| {
        #[cfg(has_webkit)]
        let web = Some(webkit6::EDITING_COMMAND_SELECT_ALL.as_str());
        #[cfg(not(has_webkit))]
        let web = None;
        if g.focus_in_list() && !g.whole_list_ready() { return; }
        if !g.edit_focused("selection.select-all", web) && g.focus_in_list() {
            g.list.selection.select_all();
        }
    }));
    add("find-next", Box::new(|g| g.find_run(true, true)));
    add("find-prev", Box::new(|g| g.find_run(true, false)));
    add("zoom-in", Box::new(|g| g.zoom_by(1.1)));
    add("zoom-out", Box::new(|g| g.zoom_by(1.0 / 1.1)));
    add("zoom-reset", Box::new(|g| g.zoom_by(0.0)));
    add("source", Box::new(|g| g.show_source(false)));
    add("headers", Box::new(|g| g.show_source(true)));
    add("print", Box::new(|g| g.print(None)));
    add("save-messages", Box::new(|g| g.save_messages()));
    add("go-next", Box::new(|g| g.go(true, false)));
    add("go-prev", Box::new(|g| g.go(false, false)));
    add("go-next-unread", Box::new(|g| g.go(true, true)));
    add("go-prev-unread", Box::new(|g| g.go(false, true)));
    for kind in ["message", "folder", "account"] {
        add(&format!("scan-{kind}"), Box::new(move |g| g.scan_selection(kind, false)));
        add(&format!("rescan-{kind}"), Box::new(move |g| g.scan_selection(kind, true)));
    }
    add("scan-cancel", Box::new(|g| g.cancel_scan()));
    add("folder-new", Box::new(|g| g.folder_new()));
    add("folder-rename", Box::new(|g| g.folder_rename()));
    add("folder-delete", Box::new(|g| g.folder_delete()));
    add("folder-read", Box::new(|g| g.folder_mark_read()));
    add("empty-trash", Box::new(|g| g.folder_empty(Some("trash"))));
    add("empty-junk", Box::new(|g| g.folder_empty(Some("junk"))));
    add("forward-attached", Box::new(|g| g.compose_from_message("forward-attached")));
    add("edit-new", Box::new(|g| g.compose_from_message("edit")));
    add("redirect", Box::new(|g| g.redirect_dialog()));
    add("from-template", Box::new(|g| g.template_dialog()));
    add("activity", Box::new(|g| g.activity_window()));
    add("calendar-activity", Box::new(|g| g.calendar_activity()));
    add("address-book", Box::new(|g| {
        g.address_book();
    }));
    add("add-sender", Box::new(|g| g.add_sender()));
    add("calendar", Box::new(|g| {
        g.calendar_window();
    }));
    add("keys", Box::new(|g| g.keys_window()));
    add("subscriptions", Box::new(|g| g.subscriptions_dialog()));
    add("delete", Box::new(|g| g.act(thurn_core::actions::Target::Trash)));
    add("archive", Box::new(|g| g.act(thurn_core::actions::Target::Archive)));
    add("junk", Box::new(|g| g.act(thurn_core::actions::Target::Junk)));
    add("toggle-read", Box::new(|g| g.toggle_flag(store::SEEN)));
    add("toggle-flag", Box::new(|g| g.toggle_flag(store::FLAGGED)));
    marks::install(gui);
    for (name, read) in [("mark-selection-read", true), ("mark-selection-unread", false)] {
        add(name, Box::new(move |g| {
            if g.large_selection() || g.list.large_thread_selected() {
                g.bulk_selected(bulk::Change::Flag(store::SEEN, Some(read)), true);
            } else {
                let rows = g.list.selected_read_targets();
                g.set_flags(rows, store::SEEN, read);
            }
        }));
    }
    add("browser", Box::new(|g| g.view_in_browser()));
    add("links", Box::new(|g| g.preview.links_btn.popup()));
    let g = Rc::downgrade(gui);
    gui.default_view_action.connect_change_state(move |action, value| {
        let Some(g) = g.upgrade() else { return };
        let Some(key @ ("clean" | "original" | "text")) = value.and_then(|v| v.str()) else { return };
        let view = DefaultView::parse(key);
        if view != g.default_view() {
            let edit = (vec!["view", "default"], thurn_core::accounts::Value::Str(key.into()));
            match thurn_core::accounts::update(&g.paths.config_file, "", &[edit]) {
                Ok(cfg) => Arc::make_mut(&mut g.cfg.borrow_mut()).view.default = cfg.view.default,
                Err(e) => {
                    g.set_status(&format!("Could not save the default message format: {e:#}"), true);
                    return;
                }
            }
        }
        // The format buttons control the current message. This is the default for the next one.
        action.set_state(&key.to_variant());
    });
    window.add_action(&gui.default_view_action);
    let threads = gio::SimpleAction::new_stateful("threads", None, &gui.threaded.get().to_variant());
    let g = Rc::downgrade(gui);
    threads.connect_activate(move |a, _| {
        let Some(g) = g.upgrade() else { return };
        let on = !g.threaded.get();
        g.threaded.set(on);
        g.plan_folder_warmup();
        a.set_state(&on.to_variant());
        g.reload_rows();
        g.save_state();
    });
    window.add_action(&threads);

    // Keep the subject (including thread controls) visible. Mailbox follows the
    // view until the user explicitly chooses its visibility in either menu.
    for &(key, _) in menus::COLUMNS {
        let Some(column) = gui.list.column(key) else { continue };
        let visible = if key == "mailbox" {
            gui.mailbox_override.get().unwrap_or(gui.view.get() == View::AllInboxes)
        } else if OPTIONAL_COLUMNS.contains(&key) {
            st.extra.iter().any(|h| h == key)
        } else {
            !st.hidden.iter().any(|h| h == key)
        };
        column.set_visible(visible);
        let action = gio::SimpleAction::new_stateful(&format!("col-{key}"), None, &visible.to_variant());
        let g = Rc::downgrade(gui);
        action.connect_activate(move |_, _| {
            let Some(g) = g.upgrade() else { return };
            let Some(c) = g.list.column(key) else { return };
            let visible = !c.is_visible();
            if key == "mailbox" { g.mailbox_override.set(Some(visible)); }
            c.set_visible(visible);
            g.save_state();
        });
        window.add_action(&action);
        column.connect_visible_notify(move |c| action.set_state(&c.is_visible().to_variant()));
    }

    let tag_menu = gio::Menu::new();
    {
        let items = gio::Menu::new();
        for (i, t) in gui.cfg().tags().iter().enumerate() {
            let label = if i < 9 { format!("{}   ({})", t.name, i + 1) } else { t.name.clone() };
            items.append(Some(&label), Some(&format!("win.tag-{}", i + 1)));
            let a = gio::SimpleAction::new(&format!("tag-{}", i + 1), None);
            let g = Rc::downgrade(gui);
            a.connect_activate(move |_, _| {
                if let Some(g) = g.upgrade() {
                    g.toggle_tag(Some(i));
                }
            });
            window.add_action(&a);
        }
        tag_menu.append_section(None, &items);
        let none = gio::Menu::new();
        none.append(Some("Remove All Tags   (0)"), Some("win.tag-0"));
        tag_menu.append_section(None, &none);
        let a = gio::SimpleAction::new("tag-0", None);
        let g = Rc::downgrade(gui);
        a.connect_activate(move |_, _| {
            if let Some(g) = g.upgrade() {
                g.toggle_tag(None);
            }
        });
        window.add_action(&a);
        if let Some(bar) = app.menubar()
            && let Some(message) = (0..bar.n_items()).find_map(|i| {
                let label = bar.item_attribute_value(i, "label", None)?.get::<String>()?;
                (label == "_Message").then(|| bar.item_link(i, "submenu"))?
            })
            && let Ok(message) = message.downcast::<gio::Menu>()
        {
            message.insert_submenu(3, Some("Tag"), &tag_menu);
        }
    }

    for name in ["compose", "reply", "reply-all", "reply-list", "forward"] {
        add(name, Box::new(move |g| g.start_compose(name)));
    }
    add("mute", Box::new(|g| g.toggle_mute()));
    add("block", Box::new(|g| g.toggle_block()));
    add("move", Box::new(|g| g.move_dialog()));
    add("settings", Box::new(settings::Settings::open));
    tag_menu
}

fn install_context_menus(gui: &Rc<Gui>, tag_menu: &gio::Menu) {
    // Select the clicked message before dispatching its context-menu action.
    let menu = gio::Menu::new();
    use menus::section;
    menu.append_section(None, &section(&[("Reply", "win.reply"), ("Reply All", "win.reply-all"), ("Reply to List", "win.reply-list"), ("Forward", "win.forward")]));
    menu.append_section(None, &section(&[("Forward as Attachment", "win.forward-attached"), ("Redirect…", "win.redirect"), ("Edit as New / Edit Draft", "win.edit-new")]));
    menu.append_submenu(Some("Tag"), tag_menu);
    let flags = gio::Menu::new();
    menu.append_section(None, &flags);
    let message_scans = gio::Menu::new();
    menu.append_section(None, &message_scans);
    menu.append_section(None, &marks::menu());
    menu.append_section(None, &section(&[("Archive", "win.archive"), ("Move To…", "win.move"), ("Copy To…", "win.copy"), ("Move to Spam", "win.junk"), ("Delete", "win.delete")]));
    menu.append_section(None, &section(&[("Create Rule from Message…", "clicked.rule-from-message"), ("Mute Thread", "win.mute"), ("Block Sender…", "win.block")]));
    menu.append_section(None, &section(&[("Open in Browser", "win.browser"), ("Message Source", "win.source")]));
    menu.append_section(None, &section(&[("Save As…", "win.save-messages"), ("Print…", "win.print")]));
    let popover = context_popover(&menu, &gui.list.view);
    marks::color_flags(popover.upcast_ref());
    // Right-clicking one of several selected messages preserves the selection.
    // Only the clicked row supplies the sender and account for a new rule.
    let clicked = gio::SimpleActionGroup::new();
    let rule = gio::SimpleAction::new("rule-from-message", None);
    let target = Rc::new(RefCell::new(None));
    let (row, weak) = (target.clone(), Rc::downgrade(gui));
    rule.connect_activate(move |_, _| {
        if let (Some(g), Some(row)) = (weak.upgrade(), row.borrow().as_ref()) {
            g.rule_from_message(row);
        }
    });
    clicked.add_action(&rule);
    popover.insert_action_group("clicked", Some(&clicked));
    let g = Rc::downgrade(gui);
    *gui.list.context.borrow_mut() = Some(Rc::new(move |pos, w, x, y| {
        let Some(g) = g.upgrade() else { return };
        if !g.list.selection.is_selected(pos) {
            g.list.selection.select_item(pos, true);
        }
        let row = g.list.row_at(pos);
        rule.set_enabled(row.is_some());
        target.replace(row);
        g.scan_menu(&message_scans, true);
        flags.remove_all();
        if g.large_selection() {
            flags.prepend(Some("Mark Selection Unread"), Some("win.mark-selection-unread"));
            flags.prepend(Some("Mark Selection Read"), Some("win.mark-selection-read"));
        } else {
            let (label, read) = g.list.read_menu_action();
            flags.prepend(Some(label), Some(if read { "win.mark-selection-read" } else { "win.mark-selection-unread" }));
        }
        popup_at(&popover, w, &g.list.view, x, y);
    }));
    let folder_scans = gio::Menu::new();
    let fpop = context_popover(&folder_menu(&folder_scans), &gui.folders.view);
    let g = Rc::downgrade(gui);
    *gui.folders.context.borrow_mut() = Some(Rc::new(move |pos, w, x, y| {
        let Some(g) = g.upgrade() else { return };
        g.folders.selection.set_selected(pos);
        g.scan_menu(&folder_scans, false);
        popup_at(&fpop, w, &g.folders.view, x, y);
    }));
}

fn install_find_bar(gui: &Rc<Gui>) {
    let f = &gui.preview.find_entry;
    let g = Rc::downgrade(gui);
    f.connect_search_changed(move |_| {
        if let Some(g) = g.upgrade() {
            g.find_run(false, true);
        }
    });
    for (sig_next, forward) in [(true, true), (false, false)] {
        let g = Rc::downgrade(gui);
        let run = move || {
            if let Some(g) = g.upgrade() {
                g.find_run(true, forward);
            }
        };
        let r = run.clone();
        if sig_next {
            f.connect_activate(move |_| r());
            f.connect_next_match(move |_| run());
            let g = Rc::downgrade(gui);
            gui.preview.find_next.connect_clicked(move |_| {
                if let Some(g) = g.upgrade() {
                    g.find_run(true, true);
                }
            });
        } else {
            f.connect_previous_match(move |_| r());
            let g = Rc::downgrade(gui);
            gui.preview.find_prev.connect_clicked(move |_| {
                if let Some(g) = g.upgrade() {
                    g.find_run(true, false);
                }
            });
        }
    }
    let keys = gtk::EventControllerKey::new();
    let g = Rc::downgrade(gui);
    keys.connect_key_pressed(move |_, k, _, m| {
        let Some(g) = g.upgrade() else { return glib::Propagation::Proceed };
        if (k == gdk::Key::Return || k == gdk::Key::KP_Enter) && m.contains(gdk::ModifierType::SHIFT_MASK) {
            g.find_run(true, false);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    f.add_controller(keys);
    let g = Rc::downgrade(gui);
    f.connect_stop_search(move |_| {
        if let Some(g) = g.upgrade() {
            g.preview.find_bar.set_visible(false);
            #[cfg(has_html_view)]
            g.html.find("", |_| {});
        }
    });
}

fn connect_navigation(gui: &Rc<Gui>) {
    // Skip message navigation shortcuts while a text field has focus.
    let keys = gtk::EventControllerKey::new();
    let g = Rc::downgrade(gui);
    keys.connect_key_pressed(move |_, k, _, m| {
        let Some(g) = g.upgrade() else { return glib::Propagation::Proceed };
        if let Some(w) = gtk::prelude::GtkWindowExt::focus(&g.window)
            && (w.is::<gtk::Text>() || w.is::<gtk::TextView>() && w.downcast_ref::<gtk::TextView>().is_some_and(|t| t.is_editable()))
        {
            return glib::Propagation::Proceed;
        }
        if m.intersects(SHORTCUT | gdk::ModifierType::ALT_MASK | gdk::ModifierType::SUPER_MASK) {
            return glib::Propagation::Proceed;
        }
        if let Some(d) = k.to_unicode().and_then(|c| c.to_digit(10)) {
            g.toggle_tag(if d == 0 { None } else { Some(d as usize - 1) });
            return glib::Propagation::Stop;
        }
        match k {
            gdk::Key::n => g.go(true, true),
            gdk::Key::p => g.go(false, true),
            gdk::Key::f | gdk::Key::bracketright => g.go(true, false),
            gdk::Key::b | gdk::Key::bracketleft => g.go(false, false),
            k if g.focus_in_list() && menus::letter(&g, k) => {}
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    gui.window.add_controller(keys);

    // Open drafts in the editor and other messages in a reader window.
    let g = Rc::downgrade(gui);
    gui.list.view.connect_activate(move |_, position| {
        let Some(g) = g.upgrade() else { return };
        g.list.selection.select_item(position, true);
        let Some(r) = g.list.selected() else { return };
        let role = g.store.folder_special(r.folder_id).ok().flatten();
        if role.as_deref() == Some("drafts") {
            g.compose_from_message("edit");
        } else if role.as_deref() == Some("templates") {
            g.new_from_template(r.id);  // Templates start a fresh composition on every use.
        } else {
            msgwin::MessageWindow::open(&g, r);
        }
    });

    // Internal drops file messages. External drops export .eml files.
    let g = Rc::downgrade(gui);
    *gui.list.drag.borrow_mut() = Some(Rc::new(move |pos| g.upgrade()?.drag_content(pos)));
    let g = Rc::downgrade(gui);
    *gui.folders.on_hover.borrow_mut() = Some(Rc::new(move |folder| {
        if let Some(g) = g.upgrade() { g.prefetch_folder(folder); }
    }));
    let g = Rc::downgrade(gui);
    *gui.folders.on_drop.borrow_mut() = Some(Rc::new(move |folder, ids, moving| {
        if let Some(g) = g.upgrade() {
            g.drop_on_folder(folder, ids, moving);
        }
    }));
}

fn first_run(gui: &Rc<Gui>, archive: Option<anyhow::Result<String>>, show_mail: bool) -> anyhow::Result<()> {
    let window = &gui.window;
    let first_run = gui.cfg().accounts.is_empty() && gui.cfg().dav.is_empty()
        && gui.cfg().local.is_empty() && !thurn_core::store::local_pim::has_collections(&gui.store)?;
    if show_mail || archive.is_some() || first_run {
        window.present();
    }
    #[cfg(target_os = "macos")]
    if let Some(renderer) = window.renderer() {
        log::info!("GTK renderer: {}", renderer.type_().name());
    }
    profile::startup(window);
    if let Some(result) = archive {
        let (title, detail) = match result {
            Ok(detail) => ("Account update", format!("{detail} Server data was left in place.")),
            Err(e) => ("Could not convert mail to a local archive", format!("{e:#}")),
        };
        gtk::AlertDialog::builder().message(title).detail(detail).build().show(Some(window));
    }
    if first_run {
        let g = gui.clone();
        glib::idle_add_local_once(move || {
            settings::Settings::open(&g);
            if let Some(settings) = g.windows.settings.borrow().as_ref() { settings.add_dialog(); }
        });
    }
    Ok(())
}
