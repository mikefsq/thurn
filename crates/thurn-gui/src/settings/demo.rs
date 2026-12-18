use super::*;

/// --demo-settings DIR: open the dialog, change two settings, save, test,
/// with screenshots (development; use a copy of a test home).
pub fn demo(gui: &Rc<Gui>, dir: std::path::PathBuf) {
    use std::time::Duration;
    if std::env::var_os("THURN_SHOT_RULES").is_some() {
        let g = gui.clone();
        glib::timeout_add_local_once(Duration::from_millis(1500), move || {
            Settings::open(&g);
            let s = g.windows.settings.borrow().clone().unwrap();
            s.fill_list(Some(""));
            for i in 0..s.page.n_pages() {
                if s.page.nth_page(Some(i)).and_then(|p| s.page.tab_label_text(&p)).is_some_and(|t| std::env::var("THURN_SHOT_RULES").is_ok_and(|w| w == t)) {
                    s.page.set_current_page(Some(i));
                }
            }
            let s2 = s.clone();
            glib::timeout_add_local_once(Duration::from_millis(1200), move || crate::compose::snapshot(&s2.window, &dir.join("settings-rules.png")));
        });
        return;
    }
    if let Ok(name) = std::env::var("THURN_SHOT_DAVPAGE") {
        let g = gui.clone();
        glib::timeout_add_local_once(Duration::from_millis(1500), move || {
            Settings::open(&g);
            let s = g.windows.settings.borrow().clone().unwrap();
            s.fill_list(Some(&name));
            let (d, s2) = (dir.clone(), s.clone());
            glib::timeout_add_local_once(Duration::from_millis(1200), move || {
                crate::compose::snapshot(&s2.window, &d.join("settings-dav.png"));
                s2.add_dialog();
                glib::timeout_add_local_once(Duration::from_millis(800), move || {
                    for w in gtk::Window::list_toplevels() {
                        if let Ok(w) = w.downcast::<gtk::Window>()
                            && w.title().is_some_and(|t| t.starts_with("Add Account"))
                        {
                            fn find(w: &gtk::Widget) -> Option<gtk::DropDown> {
                                if let Some(d) = w.downcast_ref::<gtk::DropDown>() {
                                    return Some(d.clone());
                                }
                                let mut c = w.first_child();
                                while let Some(x) = c {
                                    if let Some(d) = find(&x) {
                                        return Some(d);
                                    }
                                    c = x.next_sibling();
                                }
                                None
                            }
                            if let Some(k) = find(w.upcast_ref())
                                && let Some(i) = ACCOUNT_TYPES.iter().position(|(_, ty)| *ty == SetupType::Dav(thurn_dav::Kind::Calendars))
                            {
                                k.set_selected(i as u32);
                            }
                            let w2 = w.clone();
                            let d2 = d.clone();
                            glib::timeout_add_local_once(Duration::from_millis(500), move || crate::compose::snapshot(&w2, &d2.join("settings-add-dav.png")));
                        }
                    }
                });
            });
        });
        return;
    }
    let steps: Vec<crate::DemoStep> = vec![
        (1500, Box::new(|g, _| Settings::open(g))),
        (1200, Box::new(|g, d| {
            let s = g.windows.settings.borrow().clone().unwrap();
            crate::compose::snapshot(&s.window, &d.join("settings-0-account.png"));
            s.page.set_current_page(Some(2));
        })),
        (500, Box::new(|g, _| {
            let s = g.windows.settings.borrow().clone().unwrap();
            fn button(w: &gtk::Widget, label: &str) -> Option<gtk::Button> {
                if let Some(b) = w.downcast_ref::<gtk::Button>()
                    && b.label().as_deref() == Some(label)
                {
                    return Some(b.clone());
                }
                let mut c = w.first_child();
                while let Some(x) = c {
                    if let Some(b) = button(&x, label) {
                        return Some(b);
                    }
                    c = x.next_sibling();
                }
                None
            }
            if let Some(p) = s.page.nth_page(Some(2))
                && let Some(b) = button(&p, "Edit")
            {
                b.emit_clicked();
            }
        })),
        (800, Box::new(|g, d| {
            let s = g.windows.settings.borrow().clone().unwrap();
            crate::compose::snapshot(&s.window, &d.join("settings-0-identities.png"));
            s.page.set_current_page(Some(3));
        })),
        (800, Box::new(|g, d| {
            let s = g.windows.settings.borrow().clone().unwrap();
            crate::compose::snapshot(&s.window, &d.join("settings-0-folders.png"));
            s.page.set_current_page(Some(0));
        })),
        (600, Box::new(|g, _| {
            let s = g.windows.settings.borrow().clone().unwrap();
            if let Some(r) = s.list.row_at_index(0) {
                s.list.select_row(Some(&r));
            }
        })),
        (800, Box::new(|g, d| {
            let s = g.windows.settings.borrow().clone().unwrap();
            crate::compose::snapshot(&s.window, &d.join("settings-0-general.png"));
            s.page.set_current_page(Some(1));
        })),
        (800, Box::new(|g, d| {
            let s = g.windows.settings.borrow().clone().unwrap();
            crate::compose::snapshot(&s.window, &d.join("settings-0-signatures.png"));
            s.page.set_current_page(Some(0));
            if let Some(r) = s.list.row_at_index(1) {
                s.list.select_row(Some(&r));
            }
        })),
        (1200, Box::new(|g, d| {
            let s = g.windows.settings.borrow().clone().unwrap();
            crate::compose::snapshot(&s.window, &d.join("settings-1.png"));
            for f in s.fields.borrow().iter() {
                match f.path.join(".").as_str() {
                    "color" => f.widget.first_child().and_downcast::<gtk::ColorDialogButton>().unwrap().set_rgba(&gtk::gdk::RGBA::parse("#2ac3a2").unwrap()),
                    "identity.0.sign" => f.widget.downcast_ref::<gtk::CheckButton>().unwrap().set_active(true),
                    "folders.sent" => f.widget.downcast_ref::<gtk::DropDown>().unwrap().set_selected(1),

                    _ => {}
                }
            }
            s.save();
            let file = s.config_file();
            eprintln!(
                "demo: color = {:?}, sign = {:?}, folders.sent = {:?}, signature = {:?}, status: {}",
                accounts::get(&file, "checks", &["color"]),
                accounts::get(&file, "checks", &["identity", "0", "sign"]),
                accounts::get(&file, "checks", &["folders", "sent"]),
                accounts::get(&file, "checks", &["identity", "0", "use_signature"]),
                s.status.text()
            );
            s.test();
        })),
        (3000, Box::new(|g, d| {
            let s = g.windows.settings.borrow().clone().unwrap();
            eprintln!("demo: test: {}", s.status.text());
            crate::compose::snapshot(&s.window, &d.join("settings-2-saved.png"));
        })),
        (500, Box::new(|g, _| {
            let s = g.windows.settings.borrow().clone();
            if let Some(s) = s {
                s.close();
            }
            g.window.close();
        })),
    ];
    let mut at = 0;
    for (delay, step) in steps {
        at += delay;
        let (g, d) = (Rc::downgrade(gui), dir.clone());
        glib::timeout_add_local_once(Duration::from_millis(at), move || {
            if let Some(g) = g.upgrade() {
                step(&g, &d);
            }
        });
    }
}
