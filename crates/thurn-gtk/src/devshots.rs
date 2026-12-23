#[cfg(feature = "blitz")]
use crate::html_api::HtmlApi as _;
use super::*;

/// A step of a scripted demo: when (ms), and what (with the screenshot folder).
pub(crate) type DemoStep = (u64, Box<dyn Fn(&Rc<Gui>, &std::path::Path)>);

pub(super) fn path(file: &str) -> std::path::PathBuf {
    std::env::var_os("THURN_SHOT_DIR").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir).join(file)
}

pub(super) fn snapshot_titled(matches: impl Fn(&str) -> bool, output: &std::path::Path) {
    for window in gtk::Window::list_toplevels() {
        if let Ok(window) = window.downcast::<gtk::Window>()
            && window.title().is_some_and(|title| matches(&title))
        {
            compose::snapshot(&window, output);
        }
    }
}

pub(super) fn install(gui: &Rc<Gui>, app: &gtk::Application, screenshot: Option<std::path::PathBuf>,
    demo: Option<std::path::PathBuf>, demo_settings: Option<std::path::PathBuf>) {
    let window = &gui.window;
    if let Some(dir) = demo {
        compose::demo(gui, dir);
    }
    if let Some(dir) = demo_settings {
        settings::demo(gui, dir);
    }
    if std::env::args().any(|a| a == "--demo-quote") {
        compose::demo_quote(gui);
    }
    if let Some(dir) = std::env::args().skip_while(|a| a != "--demo-rich").nth(1) {
        compose::demo_rich(gui, dir.into());
    }
    if std::env::args().any(|a| a == "--demo-rules") {
        let g = Rc::downgrade(gui);
        glib::timeout_add_local_once(Duration::from_millis(1500), move || {
            let Some(g) = g.upgrade() else { return };
            g.list.selection.select_item(0, true);
            let first = g.list.selected().unwrap();
            g.toggle_mute();
            eprintln!("demo: muted {:?}: {:?} ({})", first.subject, first.message_id.as_ref().map(|m| g.store.is_muted(m).unwrap()), g.status.text());
            g.list.selection.select_item(1, true);
            let second = g.list.selected().unwrap();
            let studio = g.folder_state.list.borrow().iter().find(|f| f.name == "Studio").map(|f| f.id).unwrap();
            g.drop_on_folder(studio, vec![second.id], true);
            eprintln!("demo: dropped {:?} on Studio ({})", second.subject, g.status.text());
        });
        let w = window.clone();
        glib::timeout_add_local_once(Duration::from_millis(7000), move || w.close());
    }
    if let Some(folder) = std::env::args().skip_while(|a| a != "--demo-move").nth(1) {
        let g = Rc::downgrade(gui);
        glib::timeout_add_local_once(Duration::from_millis(1500), move || {
            let Some(g) = g.upgrade() else { return };
            g.list.selection.select_item(0, true);
            eprintln!("demo: moving {:?}", g.list.selected().map(|r| r.subject));
            g.move_dialog();
            for w in gtk::Window::list_toplevels() {
                let Ok(win) = w.downcast::<gtk::Window>() else { continue };
                if !win.title().is_some_and(|t| t.starts_with("Move ")) {
                    continue;
                }
                let mut stack = vec![win.upcast::<gtk::Widget>()];
                while let Some(x) = stack.pop() {
                    if let Some(e) = x.downcast_ref::<gtk::SearchEntry>() {
                        e.set_text(&folder);
                        let e2 = e.clone();
                        glib::timeout_add_local_once(Duration::from_millis(600), move || e2.emit_activate());
                    }
                    let mut c = x.first_child();
                    while let Some(ch) = c {
                        c = ch.next_sibling();
                        stack.push(ch);
                    }
                }
            }
        });
        let w = window.clone();
        glib::timeout_add_local_once(Duration::from_millis(8000), move || w.close());
    }

    // The screenshot action test runs destructive commands. Use a disposable profile.
    if screenshot.is_some() && std::env::var_os("THURN_SHOT_ACTIONS").is_some() {
        fn walk(m: &gio::MenuModel, out: &mut Vec<(String, Option<glib::Variant>, String)>) {
            for i in 0..m.n_items() {
                let label = m.item_attribute_value(i, "label", None).and_then(|v| v.get::<String>()).unwrap_or_default();
                if let Some(a) = m.item_attribute_value(i, "action", None).and_then(|v| v.get::<String>()) {
                    out.push((a, m.item_attribute_value(i, "target", None), label.clone()));
                }
                for link in ["section", "submenu"] {
                    if let Some(sub) = m.item_link(i, link) {
                        walk(&sub, out);
                    }
                }
            }
        }
        let mut items = vec![];
        if let Some(bar) = app.menubar() {
            walk(&bar, &mut items);
        }
        // Run irreversible actions and exit commands last, if enabled.
        let skip = ["app.quit", "app.close-window", "win.print", "win.accounts-import"];
        let late = ["win.delete", "win.junk", "win.archive", "win.empty-trash", "win.empty-junk", "win.folder-delete", "win.block", "win.move-again", "win.folder-rename"];
        items.retain(|(a, _, _)| !skip.contains(&a.as_str()));
        items.sort_by_key(|(a, _, _)| late.contains(&a.as_str()));
        let mut seen = std::collections::HashSet::new();
        items.retain(|(a, t, _)| seen.insert(format!("{a}{t:?}")));
        eprintln!("ACTIONS: {} to try", items.len());
        let g = Rc::downgrade(gui);
        let app2 = app.clone();
        let queue = Rc::new(RefCell::new(items.into_iter()));
        glib::timeout_add_local(Duration::from_millis(1300), move || {
            let Some(g) = g.upgrade() else { return glib::ControlFlow::Break };
            // Message actions require an active selection throughout the test.
            if g.list.selected().is_none() && g.list.len() > 0 {
                g.list.selection.select_item(0, true);
            }
            let Some((action, target, label)) = queue.borrow_mut().next() else {
                eprintln!("ACTIONS: done");
                return glib::ControlFlow::Break;
            };
            let (group, name) = action.split_once('.').unwrap_or(("win", &action));
            let found: Option<gio::Action> = if group == "app" { app2.lookup_action(name) } else { g.window.lookup_action(name) };
            let state = match &found {
                None => "MISSING",
                Some(a) if !a.is_enabled() => "DISABLED",
                Some(_) => "ok",
            };
            g.set_status("", false);
            if found.as_ref().is_some_and(|a| a.is_enabled()) {
                if group == "app" {
                    gio::prelude::ActionGroupExt::activate_action(&app2, name, target.as_ref());
                } else {
                    gio::prelude::ActionGroupExt::activate_action(&g.window, name, target.as_ref());
                }
            }
            let g2 = Rc::downgrade(&g);
            let (action, label) = (action.clone(), label.clone());
            glib::timeout_add_local_once(Duration::from_millis(900), move || {
                let Some(g) = g2.upgrade() else { return };
                let wins: Vec<String> = gtk::Window::list_toplevels().into_iter().filter_map(|w| w.downcast::<gtk::Window>().ok()).filter(|w| w.is_visible()).filter_map(|w| w.title().map(|t| t.to_string())).filter(|t| t != "thurn").collect();
                eprintln!("ACTION {action:<28} [{state}] {label:<32} status: {:?}  windows: {wins:?}", g.status.text());
                // Close each action's dialogs before testing the next command.
                for w in gtk::Window::list_toplevels() {
                    if let Ok(w) = w.downcast::<gtk::Window>()
                        && w.is_visible()
                        && !w.is::<gtk::ApplicationWindow>()
                    {
                        w.close();
                    }
                }
            });
            glib::ControlFlow::Continue
        });
    }

    if let Some(path) = screenshot {
        if let Ok(q) = std::env::var("THURN_SHOT_SEARCH") {
            gui.search.set_text(&q);
        }
        if let Ok(p) = std::env::var("THURN_SHOT_LATER_DIALOG") {
            let g = Rc::downgrade(gui);
            glib::timeout_add_local_once(Duration::from_millis(1000), move || {
                let Some(g) = g.upgrade() else { return };
                g.start_compose("compose");
                glib::timeout_add_local_once(Duration::from_millis(500), move || {
                    for w in gtk::Window::list_toplevels() {
                        if let Ok(w) = w.downcast::<gtk::Window>()
                            && w.title().is_some_and(|t| t.contains("New Message"))
                        {
                            let later = compose::find_button(w.upcast_ref(), "Send Later…");
                            if let Some(b) = later {
                                b.emit_clicked();
                            }
                        }
                    }
                    glib::timeout_add_local_once(Duration::from_millis(600), move || {
                        crate::devshots::snapshot_titled(|t| t == "Send Later", std::path::Path::new(&p));
                    });
                });
            });
        }
        let g = Rc::downgrade(gui);
        glib::timeout_add_local_once(Duration::from_millis(1500), move || {
            if let Some(g) = g.upgrade() {
                if g.list.selected().is_none() && g.list.len() > 0 {
                    g.list.selection.select_item(0, true);
                }
                if let Some(r) = g.list.selected() {
                    let thread = g.list.thread_of(r.id);
                    if thread.len() > 1 {
                        g.list.select_ids(&[thread.last().unwrap().id]);
                    }
                }
                g.show_selected(true);
                match std::env::var("THURN_SHOT_VIEW").as_deref() {
                    Ok("original") => g.preview.original_btn.emit_clicked(),
                    Ok("text") => g.preview.text_btn.emit_clicked(),
                    _ => {}
                }
                for k in std::env::var("THURN_SHOT_GO").unwrap_or_default().chars() {
                    match k {
                        'n' => g.go(true, true),
                        'p' => g.go(false, true),
                        'f' => g.go(true, false),
                        'b' => g.go(false, false),
                        _ => {}
                    }
                    eprintln!("go {k}: {}", g.list.selected().map(|r| r.subject).unwrap_or_default());
                }
                // Exercise a sync-style refresh while a message stays open.
                if std::env::var_os("THURN_SHOT_RELOAD").is_some() {
                    let before = (g.shown.get().map(|(id, _)| id), g.original.get());
                    g.reload_rows();
                    eprintln!("reload: before {before:?}, after {:?}", (g.shown.get().map(|(id, _)| id), g.original.get()));
                }
                for at in std::env::var("THURN_SHOT_SYNC").unwrap_or_default().split(',').filter_map(|t| t.parse::<u64>().ok()) {
                    let g2 = Rc::downgrade(&g);
                    glib::timeout_add_local_once(Duration::from_millis(at), move || {
                        if let Some(g) = g2.upgrade() {
                            g.engine.sync_now();
                        }
                    });
                }
                if let Ok(keys) = std::env::var("THURN_SHOT_LATER") {
                    let g2 = Rc::downgrade(&g);
                    glib::timeout_add_local_once(Duration::from_millis(1500), move || {
                        if let Some(g) = g2.upgrade() {
                            for k in keys.chars() {
                                match k {
                                    'c' => g.preview.html_btn.emit_clicked(),
                                    'o' => g.preview.original_btn.emit_clicked(),
                                    's' => g.list.view.sort_by_column(g.list.column("subject"), gtk::SortType::Ascending),
                                    d @ '0'..='9' => {
                                        let n = d.to_digit(10).unwrap_or(0) as usize;
                                        g.toggle_tag(if n == 0 { None } else { Some(n - 1) });
                                    }
                                    'z' => g.zoom_by(1.5),
                                    'C' => {
                                        let w = g.calendar_window();
                                        let view = std::env::var("THURN_SHOT_CAL").unwrap_or_default();
                                        let date = std::env::var("THURN_SHOT_DATE").ok().and_then(|d| jiff::civil::Date::strptime("%Y-%m-%d", &d).ok());
                                        w.shot_setup(&view, date);
                                        glib::timeout_add_local_once(Duration::from_millis(3500), || {
                                            crate::devshots::snapshot_titled(|t| t.starts_with("Calendar"), &crate::devshots::path("tool.png"));
                                            crate::devshots::snapshot_titled(|t| t.starts_with("Event") || t.starts_with("New Event"), &crate::devshots::path("tool2.png"));
                                        });
                                    }
                                    k @ ('B' | 'R') => {
                                        if k == 'R' { g.add_sender() } else { g.address_book().select_first_later() }
                                        glib::timeout_add_local_once(Duration::from_millis(3500), || {
                                            crate::devshots::snapshot_titled(|t| t.starts_with("Address Book"), &crate::devshots::path("tool.png"));
                                        });
                                    }
                                    'G' => gio::prelude::ActionGroupExt::activate_action(&g.window, "threads-expand", None),
                                    k @ ('X' | 'H') => {
                                        gio::prelude::ActionGroupExt::activate_action(&g.window, if k == 'X' { "doctor" } else { "shortcuts" }, None);
                                        if k == 'X' && std::env::var_os("THURN_SHOT_DOCTOR_START").is_some() {
                                            glib::timeout_add_local_once(Duration::from_millis(500), || {
                                                for w in gtk::Window::list_toplevels() {
                                                    if let Some(b) = compose::find_button(&w, "Start") {
                                                        b.emit_clicked();
                                                    }
                                                }
                                            });
                                        }
                                        glib::timeout_add_local_once(Duration::from_millis(4000), || {
                                            crate::devshots::snapshot_titled(|t| t.starts_with("Connection Doctor") || t.starts_with("Keyboard"), &crate::devshots::path("tool.png"));
                                        });
                                    }
                                    'V' => {
                                        g.calendar_activity();
                                        glib::timeout_add_local_once(Duration::from_millis(2500), || {
                                            crate::devshots::snapshot_titled(|t| t.starts_with("Calendar Activity"), &crate::devshots::path("tool.png"));
                                        });
                                    }
                                    k @ ('K' | 'Y') => {
                                        if k == 'K' { g.keys_window() } else { g.activity_window() }
                                        glib::timeout_add_local_once(Duration::from_millis(1200), || {
                                            crate::devshots::snapshot_titled(|t| t.starts_with("Keys") || t.starts_with("Activity"), &crate::devshots::path("tool.png"));
                                        });
                                    }
                                    'E' => {
                                        let raw = std::fs::read(std::env::var("THURN_SHOT_URI").unwrap_or_default()).unwrap_or_default();
                                        if let Some(a) = g.cfg().mail_accounts().next() && let Ok(d) = thurn_mail::compose::Draft::edit_as_new(&g.cfg(), &a.name, &raw, true) {
                                            compose::Compose::open(&g, d, None, None);
                                        }
                                        glib::timeout_add_local_once(Duration::from_millis(1200), || {
                                            crate::devshots::snapshot_titled(|t| !t.starts_with("thurn"), &crate::devshots::path("opened.png"));
                                        });
                                    }
                                    'O' => {
                                        let uri = std::env::var("THURN_SHOT_URI").unwrap_or_default();
                                        if uri.starts_with("mailto:") {
                                            g.open_mailto(&uri);
                                        } else {
                                            g.open_eml(std::path::Path::new(&uri));
                                        }
                                        glib::timeout_add_local_once(Duration::from_millis(1200), || {
                                            crate::devshots::snapshot_titled(|t| !t.starts_with("thurn"), &crate::devshots::path("opened.png"));
                                        });
                                    }
                                    'S' => {
                                        if let Some(account) = g.cfg().mail_accounts().next() {
                                            g.folders.select_key(std::slice::from_ref(&account.name));
                                        }
                                        g.subscriptions_dialog();
                                        glib::timeout_add_local_once(Duration::from_millis(2500), || {
                                            crate::devshots::snapshot_titled(|t| t.starts_with("Subscriptions"), &crate::devshots::path("subs.png"));
                                        });
                                    }
                                    'I' => {
                                        if let Some(a) = g.cfg().mail_accounts().next() && let Ok(d) = thurn_mail::compose::Draft::new(&g.cfg(), &a.name) {
                                            let c = compose::Compose::open(&g, d, None, None);
                                            if let Some(raw) = c.demo_inline(&crate::devshots::path("pixel.png")) {
                                                let _ = std::fs::write(crate::devshots::path("inline.eml"), raw);
                                            }
                                        }
                                    }
                                    'N' => {
                                        g.start_compose("compose");
                                        glib::timeout_add_local_once(Duration::from_millis(800), || {
                                            crate::devshots::snapshot_titled(|t| t.contains("New Message"), &crate::devshots::path("newmsg.png"));
                                        });
                                    }
                                    'T' => {
                                        g.template_dialog();
                                        glib::timeout_add_local_once(Duration::from_millis(800), || {
                                            crate::devshots::snapshot_titled(|t| t == "New Message from Template", &crate::devshots::path("templates.png"));
                                        });
                                    }
                                    #[cfg(feature = "blitz")]
                                    'J' => {
                                        let g3 = Rc::downgrade(&g);
                                        glib::timeout_add_local_once(Duration::from_millis(1000), move || {
                                            if let Some(g) = g3.upgrade() {
                                                g.html.scroll_lines(6.0);
                                            }
                                        });
                                    }
                                    'Z' => g.zoom_by(0.0),
                                    'd' => {
                                        g.act(thurn_mail::actions::Target::Trash);
                                        glib::timeout_add_local_once(Duration::from_millis(800), || {
                                            for w in gtk::Window::list_toplevels() {
                                                if let Ok(w) = w.downcast::<gtk::Window>()
                                                    && !w.is::<gtk::ApplicationWindow>()
                                                    && w.is_visible()
                                                {
                                                    compose::snapshot(&w, &crate::devshots::path("dialog.png"));
                                                }
                                            }
                                        });
                                    }
                                    'u' => g.undo_last(),
                                    'A' => {
                                        g.list.selection.select_all();
                                    }
                                    'P' => g.print(std::env::var("THURN_SHOT_PDF2").ok().map(Into::into)),
                                    'w' => {
                                        if let Some(r) = g.list.selected() {
                                            msgwin::MessageWindow::open(&g, r);
                                            glib::timeout_add_local_once(Duration::from_millis(1500), || {
                                                for w in gtk::Window::list_toplevels() {
                                                    if let Ok(w) = w.downcast::<gtk::Window>()
                                                        && w.child().is_some_and(|c| c.is::<gtk::Box>())
                                                        && w.default_width() == 900
                                                        && w.default_height() == 800
                                                    {
                                                        compose::snapshot(&w, &crate::devshots::path("msgwin.png"));
                                                    }
                                                }
                                            });
                                        }
                                    }
                                    _ => g.go(k == 'f', false),
                                }
                            }
                        }
                    });
                }
                if let Ok(t) = std::env::var("THURN_SHOT_FIND") {
                    g.find_open();
                    g.preview.find_entry.set_text(&t);
                }
                if let Ok(p) = std::env::var("THURN_SHOT_SOURCE") {
                    g.show_source(false);
                    glib::timeout_add_local_once(Duration::from_millis(800), move || {
                        crate::devshots::snapshot_titled(|t| t.starts_with("Source"), std::path::Path::new(&p));
                    });
                }
                if let Ok(p) = std::env::var("THURN_SHOT_PDF") {
                    g.print(Some(p.into()));
                }
            }
        });
        let w = window.clone();
        let wait = std::env::var("THURN_SHOT_WAIT").ok().and_then(|v| v.parse().ok()).unwrap_or(3500);
        let gd = Rc::downgrade(gui);
        glib::timeout_add_local_once(Duration::from_millis(wait), move || {
            if std::env::var_os("THURN_SHOT_DUMP").is_some()
                && let Some(g) = gd.upgrade()
            {
                fn dump(w: &gtk::Widget, depth: usize) {
                    if depth > 6 {
                        return;
                    }
                    eprintln!("{}{} {}x{} visible={}", "  ".repeat(depth), w.type_().name(), w.width(), w.height(), w.is_visible());
                    let mut c = w.first_child();
                    while let Some(x) = c {
                        dump(&x, depth + 1);
                        c = x.next_sibling();
                    }
                }
                dump(g.preview.root.upcast_ref(), 0);
            }
            let paintable = gtk::WidgetPaintable::new(Some(&w));
            let snap = gtk::Snapshot::new();
            paintable.snapshot(&snap, w.width() as f64, w.height() as f64);
            let finish = move |snap: gtk::Snapshot| {
                let saved = snap
                    .to_node()
                    .and_then(|node| w.native().and_then(|n| n.renderer()).map(|r| r.render_texture(&node, None)))
                    .map(|tex| tex.save_to_png(&path));
                match saved {
                    Some(Ok(())) => eprintln!("screenshot: {}", path.display()),
                    _ => eprintln!("screenshot failed"),
                }
                // The first-run setup dialog may still hold the screenshot
                // application open after the main window closes.
                let app = w.application();
                w.close();
                if let Some(app) = app {
                    app.quit();
                }
            };
            #[cfg(feature = "blitz")]
            if let Some(g) = gd.upgrade() && g.html.widget.is_mapped() {
                return g.html.snapshot(&g.window, snap, finish);
            }
            finish(snap);
        });
    }

}
