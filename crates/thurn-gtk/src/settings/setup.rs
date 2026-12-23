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
            SetupType::Dav(thurn_net::dav::Kind::Calendars),
        ),
        (
            "Add contacts only",
            SetupType::Dav(thurn_net::dav::Kind::Contacts),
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
pub(super) struct Feedback(Rc<RefCell<Option<FieldError>>>);

struct FieldError {
    message: gtk::Label,
    field: glib::WeakRef<gtk::Widget>,
}

impl Feedback {
    pub fn visible(&self) -> bool {
        self.0.borrow().is_some()
    }
    pub fn clear(&self) {
        let Some(error) = self.0.take() else { return };
        if let Some(field) = error.field.upgrade() {
            field.reset_state(gtk::AccessibleState::Invalid);
            field.reset_relation(gtk::AccessibleRelation::ErrorMessage);
        }
        if let Some(grid) = error.message.parent().and_downcast::<gtk::Grid>() {
            grid.remove_row(grid.query_child(&error.message).1);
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
        let field = field.as_ref();
        field.update_state(&[gtk::accessible::State::Invalid(gtk::AccessibleInvalidState::True)]);
        field.update_relation(&[gtk::accessible::Relation::ErrorMessage(&[msg.upcast_ref()])]);
        self.0.replace(Some(FieldError { message: msg, field: field.downgrade() }));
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
        thurn_base::Paths::discover()?.config_file,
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
    assert!(find(&dlg, &|l: &gtk::Label| l.text() == "Email"
        && l.mnemonic_widget().as_ref() == Some(email.upcast_ref())).is_some());
    email.set_text("me@example.org");
    click(&dlg, "Add Account");
    let error = || find(&dlg, &|l: &gtk::Label| l.text() == "Enter the IMAP server.");
    assert!(error().is_some());
    let focused = || gtk::prelude::GtkWindowExt::focus(dlg.downcast_ref::<gtk::Window>().unwrap()).unwrap();
    let server = find(&dlg, &|e: &gtk::Entry| e.placeholder_text().as_deref() == Some("imap.example.com")).unwrap();
    assert!(focused().is_ancestor(&server));
    server.set_text("imap.example.org");
    email.set_text("invalid@");
    click(&dlg, "Add Account");
    assert!(focused().is_ancestor(&email) && error().is_none());
    email.set_text("me@example.org");
    let before = std::fs::read(&g.paths.config_file).ok();
    let mut last = "IMAP";
    for (label, action) in [
        ("Google", "Continue with Google"), ("Microsoft 365", "Continue with Microsoft"),
        ("Fastmail", "Continue with Fastmail"), ("iCloud", "Add Account"), ("Local Maildir", "Add Maildir"),
        ("CalDAV", "Add Calendar Account"), ("CardDAV", "Add Contacts Account"),
        ("JMAP", "Add Account"), ("IMAP", "Add Account"),
    ] {
        click(&dlg, "Back");
        assert_eq!(focused().downcast_ref::<gtk::Button>().unwrap().label().as_deref(), Some(last));
        last = label;
        click(&dlg, label);
        assert!(find(&dlg, &|b: &gtk::Button| b.is_mapped() && b.label().as_deref() == Some(action)).is_some());
        assert!(error().is_none());
        assert_eq!(email.text(), "me@example.org");
        if label == "iCloud" {
            let apple = || find(&dlg, &|l: &gtk::Label| l.is_mapped() && l.text() == "Apple Account");
            assert!(apple().is_none());
            let mail = find(&dlg, &|b: &gtk::CheckButton| b.is_mapped() && b.label().as_deref() == Some("Mail")).unwrap();
            for service in ["Contacts", "Calendars"] {
                let check = find(&dlg, &|b: &gtk::CheckButton| b.is_mapped() && b.label().as_deref() == Some(service)).unwrap();
                assert!(!check.is_active());
                check.set_active(true);
                assert!(apple().is_some());
                mail.set_active(false);
                assert!(!email.is_mapped() && check.is_active());
                let login = apple().unwrap().mnemonic_widget().unwrap().downcast::<gtk::Entry>().unwrap();
                assert_eq!(login.placeholder_text().as_deref(), Some("me@example.org"));
                login.set_text("apple@example.org");
                mail.set_active(true);
                assert!(email.is_mapped());
                assert_eq!(email.text(), "me@example.org");
                login.set_text("");
                check.set_active(false);
                assert!(apple().is_none());
            }
            click(&dlg, "Add Account");
            assert!(find(&dlg, &|l: &gtk::Label| l.text() == "Enter your Apple app-specific password.").is_some());
        }
        // The isolated Linux runner intercepts the browser, denies consent and
        // sends the state back through the real localhost callback.
        if label == "Microsoft 365" && std::env::var_os("THURN_TEST_DENY_OAUTH").is_some() {
            use thurn_auth::secrets::{MasterPassword, open_vault};
            open_vault(&g.paths, MasterPassword::new("temporary vault".into()), true)?;
            let check = find(&dlg, &|b: &gtk::CheckButton| b.is_mapped()
                && b.label().as_deref() == Some("Override OAuth registration")).unwrap();
            check.set_active(true);
            let id = find(&dlg, &|l: &gtk::Label| l.is_mapped() && l.text() == "Application ID").unwrap()
                .mnemonic_widget().unwrap().downcast::<gtk::Entry>().unwrap();
            id.set_text("fixture");
            click(&dlg, action);
            let failure = || find(&dlg, &|l: &gtk::Label| l.is_mapped()
                && l.has_css_class("error") && !l.text().is_empty());
            wait(|| failure().is_some());
            let reason = failure().unwrap().text();
            assert!(reason.starts_with("Access was declined"), "{reason}");
            assert_eq!(focused().downcast_ref::<gtk::Button>().unwrap().label().as_deref(), Some("Retry Sign-In"));
            click(&dlg, "Retry Sign-In");
            click(&dlg, "Cancel Sign-In");
            assert_eq!(email.text(), "me@example.org");
            assert!(email.is_sensitive());
            assert_eq!(std::fs::read(&g.paths.config_file).ok(), before);
            assert!(g.cfg().accounts.is_empty());
        }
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
        if page != "local" {
            let provider = find(&dlg, &|d: &gtk::DropDown| d.is_mapped()).unwrap();
            let url = find(&dlg, &|e: &gtk::Entry| e.is_mapped()
                && e.placeholder_text().is_some_and(|p| p.starts_with("base URL"))).unwrap();
            provider.set_selected(2);
            assert_eq!(url.text(), if page == "calendars" { "https://caldav.icloud.com/" } else { "https://contacts.icloud.com/" });
            provider.set_selected(0);
            assert!(url.text().is_empty());
        }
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
    // Two painted frames: the first lays out pending changes, the second
    // shows any idle follow-up. Frames, not wall time, bound the wait.
    let settle = |window: &gtk::Window| {
        let clock = window.frame_clock().expect("mapped window");
        let target = clock.frame_counter() + 2;
        clock.begin_updating();
        wait(|| clock.frame_counter() >= target);
        clock.end_updating();
    };
    #[track_caller]
    fn button(root: &impl IsA<gtk::Widget>, label: &str) -> gtk::Button {
        let root = root.as_ref();
        let b = find(root, &|b: &gtk::Button| {
            b.is_mapped() && b.label().as_deref() == Some(label) && b.native() == root.native()
        })
        .unwrap_or_else(|| panic!("missing {label} in {}", root.type_()));
        let rect = b
            .compute_bounds(root)
            .unwrap_or_else(|| panic!("cannot measure {label} in {}", root.type_()));
        assert!(
            rect.width() > 0.
                && rect.height() > 0.
                && rect.x() >= 0.
                && rect.y() >= 0.
                && rect.x() + rect.width() <= root.width() as f32
                && rect.y() + rect.height() <= root.height() as f32,
            "{label} {rect:?} in {} {}×{}",
            root.type_(),
            root.width(),
            root.height()
        );
        b
    }
    let size = |window: &gtk::Window, w, h| {
        window.set_default_size(w, h);
        wait(|| {
            window.width() > 0 && window.width() <= w && window.height() > 0 && window.height() <= h
        });
        settle(window);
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
        wait(|| s.remove.get_visible() && s.test.get_visible());
        settle(&s.window);
        assert!(add.grab_focus() && s.window.child_focus(gtk::DirectionType::TabForward));
        assert!(s.remove.has_focus());
        assert!(s.list.width() >= 195 && s.list.width() < 340);
        let advanced = (0..s.page.n_pages()).find(|i| {
            s.page.nth_page(Some(*i)).and_then(|page| s.page.tab_label_text(&page)).as_deref() == Some("Advanced")
        }).unwrap();
        s.page.set_current_page(Some(advanced));
        let active = || find(s.page.upcast_ref(), &|l: &gtk::Label| {
            l.is_mapped() && l.text() == "Active path"
        });
        wait(|| active().is_some());
        settle(&s.window);
        let pair = active().unwrap();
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
    thurn_store::store::local_pim::create_book(&g.paths, "People")?;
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
    let draft = thurn_mail::compose::Draft::new(&g.cfg(), "first")?;
    let composer = crate::compose::Compose::open(&g, draft, None, None);
    size(composer.window(), 810, 645);
    let more = find(composer.window().upcast_ref(), &|m: &gtk::MenuButton| {
        m.is_mapped() && m.label().as_deref() == Some("More")
    })
    .unwrap();
    for label in ["Send", "Save Draft", "Attach…"] {
        assert!(button(composer.window(), label).grab_focus());
    }
    // More has its own native surface and a second copy of Send Later.
    let menu_button = |label: &str| {
        let popup = more.popover().expect("More menu");
        more.popup();
        wait(|| popup.is_mapped() && popup.width() > 0 && popup.height() > 0);
        button(&popup, label)
    };
    let later = menu_button("Send Later…");
    assert!(later.grab_focus());
    later.emit_clicked();
    let send_later = || gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Window>().ok())
        .find(|w| w.title().as_deref() == Some("Send Later") && w.is_mapped());
    wait(|| send_later().is_some());
    let dialog = send_later().unwrap();
    let go = || find(dialog.upcast_ref(), &|b: &gtk::Button| b.label().is_some_and(|l| l.starts_with("Send ")));
    wait(|| go().is_some_and(|go| go.is_sensitive() && go.label().unwrap().contains(':')));
    // Mapped comes before first size allocation. Measure only after layout.
    wait(|| dialog.width() > 0 && dialog.height() > 0);
    settle(&dialog);
    button(&dialog, "Cancel").emit_clicked();
    g.interface_points.set(Some(10));
    g.apply_text_sizes();
    size(composer.window(), 1070, 690);
    // The toolbar switches its stacks on an idle callback after resize.
    // Wait for the toolbar copy, excluding the one in More.
    let toolbar_later = find(composer.window().upcast_ref(), &|b: &gtk::Button| {
        b.label().as_deref() == Some("Send Later…") && b.native() == composer.window().native()
    })
    .expect("Send Later toolbar button");
    wait(|| toolbar_later.is_mapped() && toolbar_later.width() > 0 && toolbar_later.height() > 0);
    assert!(more.is_mapped());
    button(composer.window(), "Send Later…");
    menu_button("Save as Template");
    more.popdown();
    Ok(())
}
