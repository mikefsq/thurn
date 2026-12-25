//! State of the desktop front end. Mail state lives in App.
use crate::{commands::Commands, windows::Frames};
use std::{cell::{Cell, RefCell}, path::PathBuf, rc::{Rc, Weak}, time::Instant};
use thurn_app::{App, ui_state::{Pane, UiState}};

pub struct Gui {
    weak: Weak<Gui>,
    pub app: Rc<App>,
    pub commands: Commands,
    pub frames: Frames,
    /// Saved view settings. Areas change their own fields, then call `save_state`.
    pub state: RefCell<UiState>,
    pub state_path: PathBuf,
    /// Next planned tick.
    pub due: Cell<Option<Instant>>,
    pub quitting: Cell<bool>,
    pub system: crate::system::State,
    #[cfg(feature = "mail")]
    pub mail: crate::mail::State,
    #[cfg(feature = "compose")]
    pub compose: crate::compose::State,
    #[cfg(feature = "calendar")]
    pub calendar: crate::calendar::State,
    #[cfg(feature = "tasks")]
    pub tasks: crate::tasks::State,
    #[cfg(feature = "contacts")]
    pub address_book: crate::contacts::State,
    #[cfg(feature = "settings")]
    pub settings: crate::settings::State,
}

/// Load this front end’s layout, with defaults for a new empty profile.
fn first_state(app: &App, path: &std::path::Path) -> UiState {
    let mut state = UiState::load(path);
    if !path.exists() && app.cfg().accounts.is_empty() && app.cfg().dav.is_empty() && crate::system::screen_width() >= 1280 {
        state.layout.pane = Pane::Right;
        state.layout.multiline = true;
        state.layout.preview_lines = 1;
    }
    state
}

impl std::ops::Deref for Gui {
    type Target = App;
    fn deref(&self) -> &App { &self.app }
}

thread_local! {
    static GUI: RefCell<Option<Rc<Gui>>> = const { RefCell::new(None) };
}

impl Gui {
    pub const SERVICES: thurn_app::pim::Services = thurn_app::pim::Services {
        mail: cfg!(feature = "mail"),
        calendar: cfg!(any(feature = "calendar", feature = "tasks")),
        contacts: cfg!(feature = "contacts"),
    };

    /// Attach to a started App and install every area. No window is shown yet.
    pub fn new(app: Rc<App>) -> anyhow::Result<Rc<Self>> {
        let name = if app.services.mail { "slint-state".into() } else {
            format!("slint-state-{}{}{}", u8::from(cfg!(feature = "calendar")),
                u8::from(cfg!(feature = "tasks")), u8::from(app.services.contacts))
        };
        let state_path = app.paths.data_dir.join(name);
        let mut state = first_state(&app, &state_path);
        app.load_mail_preferences(&mut state)?;
        let gui = Rc::new_cyclic(|weak| Self {
            weak: weak.clone(),
            app,
            commands: Default::default(),
            frames: Default::default(),
            state: RefCell::new(state),
            state_path,
            due: Cell::default(),
            quitting: Cell::default(),
            system: Default::default(),
            #[cfg(feature = "mail")]
            mail: Default::default(),
            #[cfg(feature = "compose")]
            compose: Default::default(),
            #[cfg(feature = "calendar")]
            calendar: Default::default(),
            #[cfg(feature = "tasks")]
            tasks: Default::default(),
            #[cfg(feature = "contacts")]
            address_book: Default::default(),
            #[cfg(feature = "settings")]
            settings: Default::default(),
        });
        let weak: Weak<Self> = Rc::downgrade(&gui);
        gui.app.attach(weak);
        GUI.with(|g| g.replace(Some(gui.clone())));
        #[cfg(feature = "mail")]
        crate::mail::install(&gui)?;
        #[cfg(feature = "compose")]
        crate::compose::install(&gui);
        #[cfg(feature = "calendar")]
        crate::calendar::install(&gui);
        #[cfg(feature = "tasks")]
        crate::tasks::install(&gui);
        #[cfg(feature = "contacts")]
        crate::contacts::install(&gui);
        #[cfg(feature = "settings")]
        crate::settings::install(&gui);
        #[cfg(feature = "tools")]
        crate::tools::install(&gui);
        crate::system::install(&gui);
        Ok(gui)
    }

    pub fn current() -> Option<Rc<Self>> { GUI.with(|g| g.borrow().clone()) }

    pub fn forget() { GUI.with(|g| g.take()); }

    pub fn rc(&self) -> Rc<Self> { self.weak.upgrade().expect("live GUI") }

    /// For callbacks. A strong Gui inside a window callback never frees.
    pub fn weak(&self) -> Weak<Self> { self.weak.clone() }

    pub fn save_state(&self) {
        #[cfg(feature = "mail")]
        self.collect_state();
        self.save_window(&self.state.borrow(), &self.state_path);
    }

    /// Plan a tick at or before `at`.
    pub fn wake_at(&self, at: Instant) {
        if self.due.get().is_some_and(|due| due <= at) { return; }
        self.due.set(Some(at));
        let weak = self.weak();
        thurn_app::runtime::spawn(async move {
            thurn_app::runtime::sleep(at.saturating_duration_since(Instant::now())).await;
            if let Some(g) = weak.upgrade() && g.due.get() == Some(at) {
                g.due.set(None);
                g.tick();
            }
        });
    }
}
