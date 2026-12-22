//! Window lifetime is separate from the mail engine. The main window stays
//! registered while hidden, keeping the GtkApplication and its actions alive.
#[cfg(feature = "blitz")]
use crate::html_api::HtmlApi as _;
use super::*;

/// Owned by the continuation for one exit attempt. If an editor cancels,
/// validation fails, or a task blocks quitting, the request is dropped.
pub(super) enum Exit {
    Quit,
    Restart,
    Archive(thurn_core::store::verify::Request),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Action {
    Mail,
    Calendar,
    Tasks,
    NewTask,
    Contacts,
    Compose,
    Event,
    Contact,
    Settings,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Sync,
    #[cfg(target_os = "linux")]
    Quit,
    Login,
}

impl Action {
    pub fn parse(arg: &str) -> Option<Self> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        Some(match arg {
            "--mail" => Self::Mail,
            "--new-task" => Self::NewTask,
            "--tasks" => Self::Tasks,
            "--calendar" => Self::Calendar,
            "--contacts" => Self::Contacts,
            "--compose" => Self::Compose,
            "--new-event" => Self::Event,
            "--new-contact" => Self::Contact,
            "--settings" => Self::Settings,
            "--autostart" => Self::Login,
            _ => return None,
        })
    }
}

/// Desktop actions can arrive while the primary process is unlocking its vault.
pub(super) fn launches(app: &gtk::Application) -> Rc<RefCell<Vec<Action>>> {
    let queue = Rc::new(RefCell::new(Vec::new()));
    if app
        .flags()
        .contains(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
    {
        let waiting = queue.clone();
        app.connect_command_line(move |app, command| {
            let mut files = Vec::new();
            let mut actions = Vec::new();
            for arg in command.arguments().into_iter().skip(1) {
                if let Some(action) = arg.to_str().and_then(Action::parse) {
                    actions.push(action);
                } else {
                    files.push(command.create_file_for_arg(arg));
                }
            }
            if files.is_empty() && actions.is_empty() {
                actions.push(Action::Mail);
            }
            if let Some(g) = GUI.with(|g| g.borrow().clone()) {
                for action in actions {
                    if action != Action::Login {
                        g.launch(action);
                    }
                }
            } else {
                waiting.borrow_mut().extend(actions);
            }
            if !files.is_empty() {
                app.open(&files, "");
            }
            glib::ExitCode::SUCCESS
        });
    }
    queue
}

impl Gui {
    pub(super) fn launch(self: &Rc<Self>, action: Action) {
        match action {
            Action::Mail => self.window.present(),
            Action::NewTask => self.tasks_window().capture(false, None, None),
            Action::Tasks => { self.tasks_window(); }
            Action::Calendar => {
                self.calendar_window();
            }
            Action::Contacts => {
                self.address_book();
            }
            Action::Compose => {
                let before = self.send_queue.composers.borrow().len();
                self.start_compose("compose");
                // Show the status message if no sending account is available.
                if self.send_queue.composers.borrow().len() == before {
                    self.window.present();
                }
            }
            Action::Event => self.calendar_window().new_event_now(),
            Action::Contact => self.address_book().new_card(false, "", "", None),
            Action::Settings => settings::Settings::open(self),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Action::Sync => {
                self.engine.sync_now();
                self.calendar_sync.request();
                self.refresh_calendar_if_due();
                self.contact_sync.request();
                self.refresh_contacts_if_due();
            }
            #[cfg(target_os = "linux")]
            Action::Quit => self.request_quit(),
            Action::Login => {
                let prefs = &self.cfg().view;
                if !self.background_enabled() || !prefs.start_at_login || !prefs.start_hidden {
                    self.window.present();
                }
            }
        }
    }

    pub(super) fn background_enabled(&self) -> bool {
        cfg!(any(target_os = "linux", target_os = "macos"))
            && self.cfg().view.background
            && self
                .window
                .application()
                .is_some_and(|a| !a.flags().contains(gio::ApplicationFlags::NON_UNIQUE))
    }

    pub(super) fn install_lifetime(self: &Rc<Self>, app: &gtk::Application) {
        let quit = gio::SimpleAction::new("quit", None);
        let weak = self.weak.clone();
        quit.connect_activate(move |_, _| {
            if let Some(g) = weak.upgrade() {
                g.request_quit();
            }
        });
        app.add_action(&quit);

        let weak = self.weak.clone();
        self.window.connect_close_request(move |window| {
            let Some(g) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if !g.send_queue.pending.borrow().is_empty() {
                if !g.background_enabled() { g.request_quit(); return glib::Propagation::Stop; }
                g.set_status("Wait for pending sends or undo them before hiding Mail.", false);
                return glib::Propagation::Stop;
            }
            if g.background_enabled()
                || window
                    .application()
                    .is_some_and(|app| app.windows().iter().any(|w| w != window && w.is_visible()))
            {
                g.save_state();
                if g.shown_at.take().is_some() {
                    g.preview.arm_read.set(true);
                }
                g.preview.show_status("");
                window.set_visible(false);
                #[cfg(target_os = "macos")]
                if macos::needs_surface_reset() && window.is_realized() && !window.is_mapped() {
                    gtk::prelude::WidgetExt::unrealize(window);
                }
                #[cfg(feature = "blitz")]
                g.html.release();
            } else {
                g.request_quit();
            }
            glib::Propagation::Stop
        });
        let weak = self.weak.clone();
        self.window.connect_show(move |_| {
            if let Some(g) = weak.upgrade() {
                g.show_selected_again();
            }
        });
        let weak = self.weak.clone();
        app.connect_window_removed(move |_, _| {
            // Closing the last non-mail window can also finish a foreground session.
            let weak = weak.clone();
            glib::idle_add_local_once(move || {
                if let Some(g) = weak.upgrade()
                    && !g.quitting.get()
                    && !g.background_enabled()
                    && let Some(app) = g.application.upgrade()
                    && !app.windows().iter().any(|w| w.is_visible())
                {
                    g.request_quit();
                }
            });
        });
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        self.tray.configure(self);
    }

    pub(super) fn request_quit(&self) {
        // Second quit stop wait on slow flag saves. Engine stop still drain queued saves.
        if self.flags_exit.take() {
            let exit = self.pending_exit.take().unwrap_or(Exit::Quit);
            self.continue_exit(exit);
            return;
        }
        self.begin_exit(Exit::Quit);
    }

    pub(super) fn resume_exit(&self) {
        let pending = self.pending_exit.take();
        if let Some(exit) = pending { self.begin_exit(exit); }
    }

    pub(super) fn begin_exit(&self, exit: Exit) {
        if self.quitting.get() || self.pending_exit.borrow().is_some() {
            return;
        }
        if self.engine.applying.get() {
            self.window.present();
            self.set_status(
                "Wait for settings to finish applying before quitting.",
                false,
            );
            return;
        }
        if self.pending_flags.get() != 0 {
            self.pending_exit.replace(Some(exit));
            self.flags_exit.set(true);
            self.set_status("Saving message flags before quitting… Quit again to stop waiting.", false);
            return;
        }
        self.continue_exit(exit);
    }

    fn continue_exit(&self, exit: Exit) {
        if let Some(tasks) = self.windows.tasks.borrow().clone() && tasks.prevent_quit() { return; }
        let calendar = self.windows.calendar.borrow().clone();
        if let Some(calendar) = calendar.filter(|c| c.has_event_edits()) {
            calendar.window.present();
            let weak = self.weak.clone();
            calendar.leave_editor(move |_| if let Some(g) = weak.upgrade() { g.begin_exit(exit); });
            return;
        }
        let settings = self.windows.settings.borrow().clone();
        if let Some(s) = settings.filter(|s| s.dirty()) {
            let weak = self.weak.clone();
            s.leave(move |_| if let Some(g) = weak.upgrade() { g.begin_exit(exit); });
            return;
        }
        let book = self.windows.address_book.borrow().clone();
        if let Some(book) = book.filter(|b| b.dirty()) {
            book.window.present();
            let gui = book.gui();
            book.leave_form(move |book| {
                book.window.close();
                if let Some(g) = gui { g.begin_exit(exit); }
            });
            return;
        }
        if !self.send_queue.pending.borrow().is_empty() {
            self.window.present();
            self.pending_exit.replace(Some(exit));
            self.set_status("Thurn will quit after sending. Undo Send keeps it open.", false);
            return;
        }
        if self.send_queue.composers.borrow().iter().any(|c| c.busy()) {
            self.pending_exit.replace(Some(exit));
            self.set_status("Waiting for the compose operation to finish…", false);
            return;
        }
        if self.window.is_visible() {
            self.save_state();
        }
        // One draft prompt at a time. A Save or Discard resumes this check.
        let open = self.send_queue.composers.borrow().clone();
        for c in open {
            c.close();
            if self
                .send_queue.composers
                .borrow()
                .iter()
                .any(|other| Rc::ptr_eq(&c, other))
            {
                self.pending_exit.replace(Some(exit));
                return;
            }
        }
        let launch = match exit {
            Exit::Quit => Ok(()),
            Exit::Restart => self.launch_replacement(None),
            Exit::Archive(request) => self.launch_replacement(Some(request)),
        };
        if let Err(e) = launch {
            self.window.present();
            self.set_status(&format!("Could not restart: {e}"), true);
            return;
        }
        self.quitting.set(true);
        self.cancel_scan();
        let settings = self.windows.settings.borrow().clone();
        if let Some(s) = settings {
            s.close();
        }
        // A native close can detach Mail before the last window is removed.
        // Quit the owning application even when Mail no longer has one.
        if let Some(app) = self.application.upgrade() {
            log::info!("Quitting Thurn (pid {})", std::process::id());
            app.quit();
            for window in app.windows() {
                window.destroy();
            }
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn desktop_exec(path: &std::path::Path) -> std::io::Result<String> {
    let name = path
        .to_str()
        .filter(|s| !s.chars().any(char::is_control))
        .ok_or_else(|| std::io::Error::other("Invalid desktop executable path"))?;
    let mut quoted = String::from("\"");
    for c in name.chars() {
        match c {
            '\\' | '"' | '`' | '$' => quoted.push('\\'),
            '%' => quoted.push('%'),
            _ => {}
        }
        quoted.push(c);
    }
    quoted.push('"');
    Ok(quoted.replace('\\', "\\\\"))
}

#[cfg(target_os = "linux")]
pub(super) fn autostart(enabled: bool) -> anyhow::Result<()> {
    let dir = glib::user_config_dir().join("autostart");
    let path = dir.join("dev.thurn.Mail-background.desktop");
    if enabled {
        let exec = desktop_exec(&std::env::current_exe()?)?;
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=Thurn\nIcon=dev.thurn.Mail\nExec={exec} --autostart\n"
        );
        std::fs::create_dir_all(dir)?;
        gio::File::for_path(path).replace_contents(
            entry.as_bytes(),
            None,
            false,
            gio::FileCreateFlags::REPLACE_DESTINATION,
            gio::Cancellable::NONE,
        )?;
    } else if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(e.into());
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn desktop_commands_quote_the_binary_and_match_the_launcher() {
        assert_eq!(
            desktop_exec(std::path::Path::new("/a b/100%/thurn")).unwrap(),
            "\"/a b/100%%/thurn\""
        );
        assert!(desktop_exec(std::path::Path::new("/bad\npath")).is_err());
        let desktop = include_str!("../../../packaging/dev.thurn.Mail.desktop");
        for arg in desktop
            .lines()
            .filter_map(|line| line.strip_prefix("Exec=thurn "))
        {
            assert!(arg == "%U" || Action::parse(arg).is_some(), "{arg}");
        }
    }

    #[test]
    #[ignore = "requires a GTK display, session bus and isolated THURN_HOME and XDG_CONFIG_HOME"]
    fn background_windows_and_settings() -> anyhow::Result<()> {
        let home = std::path::PathBuf::from(std::env::var("THURN_HOME")?);
        assert!(home.is_absolute() && home.read_dir()?.next().is_none());
        assert_eq!(glib::user_config_dir(), home.join("cfg"));
        let paths = Paths::discover()?;
        assert_eq!(paths.config_file, home.join("config.toml"));
        let cfg = Config::load_for_setup(&paths.config_file)?;
        assert!(
            !cfg.view.background
                && !cfg.view.start_at_login
                && !cfg.view.start_hidden
                && !cfg.view.tray_events
        );
        thurn_core::store::local_pim::create_book(&paths, "Local")?;
        gtk::init()?;
        let app = gtk::Application::builder()
            .application_id("dev.thurn.TestBackground")
            .build();
        app.register(gio::Cancellable::NONE)?;
        crate::build(&app, None, None, None, None)?;
        let g = GUI.with(|g| g.borrow().clone()).unwrap();
        let mut prefs = (*g.cfg()).clone();
        prefs.view.background = true;
        prefs.view.start_at_login = true;
        g.apply_settings(prefs.clone(), false);
        let path = home.join("cfg/autostart/dev.thurn.Mail-background.desktop");
        assert!(std::fs::read_to_string(&path)?.contains(" --autostart"));
        let calendar = g.calendar_window();
        let contacts = g.address_book();
        assert!(
            calendar.window.transient_for().is_none() && contacts.window.transient_for().is_none()
        );
        g.window.close();
        assert!(!g.window.is_visible());
        assert!(calendar.window.is_visible() && contacts.window.is_visible());
        calendar.window.close();
        contacts.window.close();
        assert!(!g.quitting.get());
        g.launch(Action::Mail);
        assert!(g.window.is_visible());
        g.window.close();
        prefs.view.background = false;
        g.apply_settings(prefs, false);
        assert!(g.window.is_visible() && !path.exists());
        let calendar = g.calendar_window();
        g.window.close();
        assert!(calendar.window.is_visible() && !g.quitting.get());
        // Close Window must still target Calendar before the next focus event.
        gio::prelude::ActionGroupExt::activate_action(&app, "close-window", None);
        assert!(!calendar.window.is_visible());
        let start = Instant::now();
        while !g.quitting.get() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "foreground session stayed open"
            );
            glib::MainContext::default().iteration(false);
        }
        Ok(())
    }
}
