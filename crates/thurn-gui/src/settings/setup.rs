//! Reuse account setup from the empty mailbox, including after the last removal.
use super::*;

impl Gui {
    pub(crate) fn update_workspace(&self) {
        let mail = self.cfg().mailbox_names().next().is_some();
        self.workspace
            .set_visible_child_name(if mail { "mail" } else { "welcome" });
    }
}

pub(crate) fn install_welcome(gui: &Rc<Gui>) {
    let panel = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(10)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .margin_top(24)
        .margin_bottom(24)
        .build();
    panel.append(
        &gtk::Image::builder()
            .icon_name("mail-unread-symbolic")
            .pixel_size(48)
            .build(),
    );
    panel.append(
        &gtk::Label::builder()
            .label("Welcome to Thurn")
            .css_classes(["title-1"])
            .margin_bottom(10)
            .build(),
    );
    for (label, initial) in [
        ("Connect an account", SetupType::Choose),
        ("Open or create a local Maildir", SetupType::Local),
        (
            "Add calendars only",
            SetupType::Dav(thurn_dav::Kind::Calendars),
        ),
        (
            "Add contacts only",
            SetupType::Dav(thurn_dav::Kind::Contacts),
        ),
    ] {
        let button = gtk::Button::with_label(label);
        if initial == SetupType::Choose {
            button.add_css_class("suggested-action");
        }
        let weak = Rc::downgrade(gui);
        button.connect_clicked(move |_| {
            let Some(g) = weak.upgrade() else { return };
            let existing = g.windows.settings.borrow().clone();
            if let Some(s) = existing {
                s.window.present();
                s.leave(move |s| s.setup(&s.window, initial));
            } else {
                Settings::create(&g).setup(&g.window, initial);
            }
        });
        panel.append(&button);
    }
    panel.append(
        &gtk::Button::builder()
            .label("Import accounts")
            .action_name("win.accounts-import")
            .build(),
    );
    let scroll = gtk::ScrolledWindow::builder().child(&panel).build();
    gui.workspace.add_named(&scroll, Some("welcome"));
    gui.update_workspace();
}

pub(super) fn chooser(selection: &gtk::SingleSelection) -> gtk::Grid {
    let grid = gtk::Grid::builder().row_spacing(8).column_spacing(8).column_homogeneous(true)
        .margin_top(14).margin_bottom(16).margin_start(16).margin_end(16).build();
    let mut manual = 0;
    let mut row = 0;
    for (i, (name, kind)) in ACCOUNT_TYPES.iter().enumerate().skip(1) {
        let button = gtk::Button::with_label(name);
        let selection = selection.clone();
        button.connect_clicked(move |_| selection.set_selected(i as u32));
        if matches!(kind, SetupType::Imap | SetupType::Jmap | SetupType::Dav(_)) {
            if manual == 0 {
                grid.attach(&gtk::Label::builder().label("Manual setup").xalign(0.).margin_top(10)
                    .css_classes(["section-title"]).build(), 0, row, 2, 1);
                row += 1;
            }
            grid.attach(&button, manual % 2, row + manual / 2, 1, 1);
            manual += 1;
        } else {
            grid.attach(&button, 0, row, 2, 1);
            row += 1;
        }
    }
    grid
}

// Reserve a row only while an error is visible. Query the live grid because
// OAuth registration inserts extra fields between the original form rows.
#[derive(Clone, Default)]
pub(super) struct Feedback(Rc<RefCell<Option<gtk::Label>>>);

impl Feedback {
    pub fn visible(&self) -> bool {
        self.0.borrow().is_some()
    }
    pub fn clear(&self) {
        if let Some(msg) = self.0.take()
            && let Some(grid) = msg.parent().and_downcast::<gtk::Grid>()
        {
            grid.remove_row(grid.query_child(&msg).1);
        }
    }

    pub fn show(&self, field: &impl IsA<gtk::Widget>, detail: &str) {
        self.clear();
        let Some(grid) = field.parent().and_downcast::<gtk::Grid>() else {
            return;
        };
        let (column, row, width, _) = grid.query_child(field);
        let msg = gtk::Label::builder()
            .label(detail)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .xalign(0.)
            .max_width_chars(40)
            .css_classes(["error"])
            .build();
        grid.insert_row(row + 1);
        grid.attach(&msg, column, row + 1, width, 1);
        self.0.replace(Some(msg));
        field.grab_focus();
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires GTK and an empty temporary THURN_HOME"]
fn welcome_account_setup() -> anyhow::Result<()> {
    let home = std::path::PathBuf::from(std::env::var("THURN_HOME")?);
    assert!(home.is_absolute() && home.read_dir()?.next().is_none());
    assert_eq!(
        thurn_core::Paths::discover()?.config_file,
        home.join("config.toml")
    );
    gtk::init()?;
    let app = gtk::Application::builder()
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE)?;
    crate::build(&app, None, None, None, None)?;
    let g = crate::GUI.with(|gui| gui.borrow().clone().unwrap());
    use crate::{live::tests::wait, local_pim_test::find};
    let click = |root: &gtk::Widget, label: &str| {
        find(root, &|b: &gtk::Button| {
            b.is_mapped() && b.label().as_deref() == Some(label)
        })
        .unwrap_or_else(|| panic!("missing {label}"))
        .emit_clicked();
    };
    wait(|| g.workspace.is_mapped());
    assert_eq!(g.workspace.visible_child_name().as_deref(), Some("welcome"));
    assert!(g.windows.settings.borrow().is_none());
    let open = |label: &str| {
        click(g.workspace.upcast_ref(), label);
        let dlg = gtk::Window::list_toplevels()
            .into_iter()
            .find(|w| {
                w.is_visible()
                    && w.downcast_ref::<gtk::Window>()
                        .is_some_and(|w| w.title().as_deref() == Some("Add Account — thurn"))
            })
            .unwrap();
        wait(|| dlg.is_mapped());
        assert!(
            !g.windows
                .settings
                .borrow()
                .as_ref()
                .unwrap()
                .window
                .is_visible()
        );
        dlg
    };
    let dlg = open("Connect an account");
    click(&dlg, "IMAP");
    let email = find(&dlg, &|e: &gtk::Entry| {
        e.placeholder_text().as_deref() == Some("me@example.com")
    })
    .unwrap();
    email.set_text("me@example.org");
    click(&dlg, "Add Account");
    let error = || find(&dlg, &|l: &gtk::Label| l.text() == "Enter the IMAP server.");
    assert!(error().is_some());
    for (label, action) in [
        ("Google", "Continue with Google"), ("Microsoft 365", "Continue with Microsoft"),
        ("Fastmail", "Continue with Fastmail"), ("Local Maildir", "Add Maildir"),
        ("CalDAV", "Add Calendar Account"), ("CardDAV", "Add Contacts Account"),
        ("JMAP", "Add Account"), ("IMAP", "Add Account"),
    ] {
        click(&dlg, "Back");
        click(&dlg, label);
        assert!(find(&dlg, &|b: &gtk::Button| b.is_mapped() && b.label().as_deref() == Some(action)).is_some());
        assert!(error().is_none());
        assert_eq!(email.text(), "me@example.org");
    }
    click(&dlg, "Cancel");
    wait(|| g.windows.settings.borrow().is_none());
    for (label, page) in [
        ("Add calendars only", "calendars"),
        ("Add contacts only", "contacts"),
        ("Open or create a local Maildir", "local"),
    ] {
        let dlg = open(label);
        assert!(
            find(&dlg, &|s: &gtk::Stack| s.visible_child_name().as_deref()
                == Some(page))
            .is_some()
        );
        click(&dlg, "Cancel");
        wait(|| g.windows.settings.borrow().is_none());
    }
    let dlg = open("Open or create a local Maildir");
    let directory = find(&dlg, &|e: &gtk::Entry| {
        e.placeholder_text().as_deref() == Some("Maildir folder")
    })
    .unwrap();
    let path = home.join("archive");
    directory.set_text(path.to_str().unwrap());
    find(&dlg, &|b: &gtk::CheckButton| {
        b.label().as_deref() == Some("Create a new Maildir")
    })
    .unwrap()
    .set_active(true);
    click(&dlg, "Create Archive");
    wait(|| g.workspace.visible_child_name().as_deref() == Some("mail"));
    assert!(path.join("cur").is_dir() || path.join("INBOX/cur").is_dir());
    assert!(g.windows.settings.borrow().is_none());
    Ok(())
}

#[test]
#[ignore = "requires GTK and an empty temporary THURN_HOME"]
fn responsive_windows() -> anyhow::Result<()> {
    use crate::{
        live::tests::{test_mailboxes, wait},
        local_pim_test::find,
    };
    let (_app, g, _db, _, _) = test_mailboxes()?;
    let settle = || {
        let start = std::time::Instant::now();
        wait(|| start.elapsed().as_millis() >= 150);
    };
    let button = |window: &gtk::Window, label: &str| {
        let b = find(window.upcast_ref(), &|b: &gtk::Button| {
            b.is_mapped() && b.label().as_deref() == Some(label)
        })
        .unwrap_or_else(|| panic!("missing {label}"));
        let rect = b.compute_bounds(window).unwrap();
        assert!(
            rect.x() >= 0.
                && rect.y() >= 0.
                && rect.x() + rect.width() <= window.width() as f32
                && rect.y() + rect.height() <= window.height() as f32,
            "{label} {rect:?}"
        );
        b
    };
    let size = |window: &gtk::Window, w, h| {
        window.set_default_size(w, h);
        wait(|| {
            window.width() > 0 && window.width() <= w && window.height() > 0 && window.height() <= h
        });
        settle();
        assert!(window.width() <= w && window.height() <= h);
    };
    g.interface_points.set(Some(10));
    g.apply_text_sizes();
    Settings::open(&g);
    for pass in 0..2 {
        let s = g.windows.settings.borrow().clone().unwrap();
        s.list.select_row(s.list.row_at_index(0).as_ref());
        size(&s.window, 1040, 700);
        g.interface_points.set(Some(14));
        g.apply_text_sizes();
        size(&s.window, 845, 620);
        assert!(!s.dirty());
        let add = button(&s.window, "Add Account…");
        assert!(add.grab_focus());
        assert!(s.window.child_focus(gtk::DirectionType::TabForward));
        assert!(!s.remove.get_visible() && !s.test.get_visible());
        for label in ["Revert", "Save"] {
            assert!(button(&s.window, label).grab_focus());
        }
        let row = s.list.row_at_index(1).unwrap();
        assert!(row.tooltip_text().unwrap().contains("first"));
        s.list.select_row(Some(&row));
        settle();
        assert!(s.remove.get_visible() && s.test.get_visible());
        assert!(add.grab_focus() && s.window.child_focus(gtk::DirectionType::TabForward));
        assert!(s.remove.has_focus());
        assert!(s.list.width() >= 195 && s.list.width() < 340);
        let advanced = (0..s.page.n_pages()).find(|i| {
            s.page.nth_page(Some(*i)).and_then(|page| s.page.tab_label_text(&page)).as_deref() == Some("Advanced")
        }).unwrap();
        s.page.set_current_page(Some(advanced));
        settle();
        let pair = find(s.page.upcast_ref(), &|l: &gtk::Label| {
            l.is_mapped() && l.text() == "Active path"
        })
        .unwrap();
        let grid = pair.parent().and_downcast::<gtk::Grid>().unwrap();
        assert_eq!(grid.query_child(&pair).2, 2);
        assert_eq!(pair.xalign(), 0.);
        g.interface_points.set(Some(10));
        g.apply_text_sizes();
        wait(|| pair.xalign() == 1.);
        g.interface_points.set(Some(14));
        g.apply_text_sizes();
        wait(|| pair.xalign() == 0.);
        s.window.close();
        if pass == 0 {
            Settings::open(&g);
        }
    }
    size(g.window.upcast_ref(), 1020, 700);
    thurn_core::store::local_pim::create_book(&g.paths, "People")?;
    let contacts = g.address_book();
    size(&contacts.window, 1040, 695);
    let save_visible = || find(contacts.window.upcast_ref(), &|b: &gtk::Button| {
        b.is_mapped() && b.label().as_deref() == Some("Save")
    }).is_some();
    assert!(!save_visible());
    button(&contacts.window, "New Contact").emit_clicked();
    wait(save_visible);
    size(&contacts.window, 1040, 695);
    for label in ["Save", "Revert", "New Contact"] {
        let b = button(&contacts.window, label);
        assert!(b.ancestor(gtk::ScrolledWindow::static_type()).is_none() || label == "New Contact");
    }
    let calendar = g.calendar_window();
    size(&calendar.window, 1040, 705);
    button(&calendar.window, "Today");
    let draft = thurn_core::compose::Draft::new(&g.cfg(), "first")?;
    let composer = crate::compose::Compose::open(&g, draft, None, None);
    size(composer.window(), 810, 645);
    let more = find(composer.window().upcast_ref(), &|m: &gtk::MenuButton| {
        m.is_mapped() && m.label().as_deref() == Some("More")
    })
    .unwrap();
    for label in ["Send", "Save Draft", "Attach…"] {
        assert!(button(composer.window(), label).grab_focus());
    }
    more.popup();
    settle();
    let later = button(composer.window(), "Send Later…");
    assert!(later.grab_focus());
    later.emit_clicked();
    let dialog = gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Window>().ok())
        .find(|w| w.title().as_deref() == Some("Send Later"))
        .unwrap();
    settle();
    let go = find(dialog.upcast_ref(), &|b: &gtk::Button| b.label().is_some_and(|l| l.starts_with("Send "))).unwrap();
    assert!(go.is_sensitive() && go.label().unwrap().contains(':'));
    button(&dialog, "Cancel").emit_clicked();
    g.interface_points.set(Some(10));
    g.apply_text_sizes();
    size(composer.window(), 1070, 690);
    assert!(more.is_mapped());
    button(composer.window(), "Send Later…");
    more.popup();
    settle();
    button(composer.window(), "Save as Template");
    more.popdown();
    Ok(())
}
