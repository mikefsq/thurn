use super::*;

pub(crate) fn wait_for_popup(view: &gtk::Widget) -> gtk::Popover {
    let popup = || find(view, &|p: &gtk::Popover| p.is_mapped());
    crate::live::tests::wait(|| popup().is_some());
    popup().unwrap()
}

pub(crate) fn find<T: IsA<gtk::Widget>>(w: &gtk::Widget, matches: &impl Fn(&T) -> bool) -> Option<T> {
    if let Ok(t) = w.clone().downcast::<T>()
        && matches(&t)
    {
        return Some(t);
    }
    let mut child = w.first_child();
    while let Some(c) = child {
        if let Some(t) = find(&c, matches) {
            return Some(t);
        }
        child = c.next_sibling();
    }
    None
}

#[test]
#[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
fn local_collection_dialogs_without_mail() -> anyhow::Result<()> {
    fn window(title: &str) -> gtk::Widget {
        gtk::Window::list_toplevels()
            .into_iter()
            .find(|w| {
                w.downcast_ref::<gtk::Window>()
                    .is_some_and(|w| w.title().as_deref() == Some(title))
            })
            .unwrap_or_else(|| panic!("missing {title}"))
    }
    // Wait for the compositor to present the window before interacting with it.
    fn present(title: &str) {
        let w = window(title);
        let drawn = Rc::new(std::cell::Cell::new(false));
        let ready = drawn.clone();
        w.add_tick_callback(move |_, _| {
            ready.set(true);
            glib::ControlFlow::Break
        });
        let start = std::time::Instant::now();
        while !drawn.get() || start.elapsed().as_millis() < 180 {
            assert!(start.elapsed().as_secs() < 5, "window not drawn: {title}");
            glib::MainContext::default().iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
    }
    fn click(title: &str, label: &str) {
        find(&window(title), &|b: &gtk::Button| {
            b.label().as_deref() == Some(label)
        })
        .unwrap()
        .emit_clicked();
    }
    let home = std::path::PathBuf::from(std::env::var("THURN_HOME")?);
    assert!(home.is_absolute() && home.read_dir()?.next().is_none());
    let paths = Paths::discover()?;
    assert_eq!(paths.config_file, home.join("config.toml"));
    Config::load_for_setup(&paths.config_file)?;
    thurn_store::store::local_pim::create_book(&paths, "First")?;
    gtk::init()?;
    let app = gtk::Application::builder()
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE)?;
    build(&app, None, None, None, None)?;
    let gui = GUI.with(|g| g.borrow().clone()).unwrap();
    present("thurn");
    gui.address_book();
    present("Address Book — thurn");
    gui.calendar_window();
    present("Calendar — thurn");
    for (main, add, dialog, save) in [
        (
            "Address Book — thurn",
            "+ Local Address Book",
            "New Local Address Book",
            "Create",
        ),
        (
            "Calendar — thurn",
            "+ Calendar",
            "New Calendar",
            "Create Calendar",
        ),
    ] {
        click(main, add);
        present(dialog);
        let win = window(dialog);
        let entry = find(&win, &|_: &gtk::Entry| true).unwrap();
        let action = find(&win, &|b: &gtk::Button| b.label().as_deref() == Some(save)).unwrap();
        assert!(find(&win, &|l: &gtk::Label| l.mnemonic_widget().as_ref() == Some(entry.upcast_ref())).is_some());
        assert!(gtk::prelude::GtkWindowExt::focus(win.downcast_ref::<gtk::Window>().unwrap()).unwrap().is_ancestor(&entry));
        entry.set_text("   ");
        assert!(!action.is_sensitive());
        entry.set_text("Offline");
        assert!(action.is_sensitive() && entry.activates_default());
        click(dialog, save);
        let start = std::time::Instant::now();
        while find(&window(main), &|l: &gtk::Label| l.text() == "Offline").is_none() {
            assert!(
                start.elapsed().as_secs() < 5,
                "missing collection in {main}"
            );
            glib::MainContext::default().iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    assert!(gui.windows.settings.borrow().is_none());
    assert_eq!(gui.store.books()?.len(), 2);
    assert_eq!(gui.store.calendars()?.len(), 1);
    gui.window.close();
    Ok(())
}
