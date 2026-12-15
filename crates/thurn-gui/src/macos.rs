//! AppKit integration. GTK owns the main thread and application lifecycle.
use gtk::{gio, prelude::*};
use std::{
    ffi::{CString, c_char},
    rc::Rc,
};

unsafe extern "C" {
    fn thurn_follow_appearance(apply: extern "C" fn(bool));
    fn thurn_badge(count: i64);
    #[cfg(test)]
    fn thurn_badge_count() -> i64;
    fn thurn_notifications_init(open: extern "C" fn(i64));
    fn thurn_notify(key: *const c_char, title: *const c_char, body: *const c_char, message: i64);
}

pub(super) fn follow_appearance() {
    extern "C" fn apply(dark: bool) {
        let Some(settings) = gtk::Settings::default() else {
            return;
        };
        // GTK 4.20 introduced the color scheme setting. Look it up at runtime
        // so the app can still run with GTK 4.12 through 4.18.
        let scheme = "gtk-interface-color-scheme";
        if let Some(prop) = settings.find_property(scheme)
            && let Some(values) = gtk::glib::EnumClass::with_type(prop.value_type())
            && let Some(value) = values.to_value_by_nick(if dark { "dark" } else { "light" })
        {
            settings.set_property_from_value(scheme, &value);
        } else {
            settings.set_gtk_application_prefer_dark_theme(dark);
        }
    }
    // SAFETY: AppKit delivers NSApp appearance changes on the GTK main
    // thread. The callback has no borrowed state and lives for the process.
    unsafe { thurn_follow_appearance(apply) };
}

pub(super) fn legacy_points(value: &str) -> Option<i32> {
    let percent = value
        .parse::<i32>()
        .ok()
        .filter(|p| (80..=200).contains(p))?;
    Some(((crate::theme::font_points() * percent + 50) / 100).clamp(crate::theme::MIN_PT, crate::theme::MAX_PT))
}

#[test]
fn appearance_migrates_percentages_and_preserves_reader_zoom() -> std::io::Result<()> {
    let dir = std::env::temp_dir().join(format!("thurn-size-{}", gtk::glib::uuid_string_random()));
    std::fs::create_dir(&dir)?;
    let path = dir.join("gui-state");
    let initial = crate::UiState::load(&path);
    assert_eq!(initial.interface_points, None);
    assert!(!initial.hide_menu_bar);
    for (name, percent, points) in [
        ("list_text_size", 120, 14),
        ("interface_text_size", 110, 13),
    ] {
        std::fs::write(&path, format!("{name} = {percent}\n"))?;
        let mut state = crate::UiState::load(&path);
        assert_eq!(state.interface_points, Some(points));
        state.hide_menu_bar = true;
        state.zoom = 1.5;
        state.save(&path);
        let saved = crate::UiState::load(&path);
        assert_eq!(saved.interface_points, Some(points));
        assert!(saved.hide_menu_bar);
        assert_eq!(saved.zoom, 1.5);
    }
    std::fs::write(&path, "interface_points = 0\n")?;
    assert_eq!(crate::UiState::load(&path).interface_points, None);
    std::fs::remove_file(path)?;
    std::fs::remove_dir(dir)
}

pub(super) struct Badge {
    active: bool,
}

impl Badge {
    pub fn new(app: &gtk::Application) -> Rc<Self> {
        Rc::new(Self {
            active: !app.flags().contains(gio::ApplicationFlags::NON_UNIQUE),
        })
    }

    pub fn update(&self, enabled: bool, unread: i64) {
        let count = if enabled { unread.max(0) } else { 0 };
        if self.active {
            // SAFETY: only called from GTK's main thread.
            unsafe { thurn_badge(count) };
        }
    }

    #[cfg(test)]
    pub fn count(&self) -> i64 {
        // SAFETY: the GTK integration test reads the actual AppKit label
        // on the same main thread that updates it.
        unsafe { thurn_badge_count() }
    }
}

pub(super) fn init_notifications() {
    extern "C" fn open(id: i64) {
        gtk::glib::idle_add_local_once(move || {
            if let Some(gui) = crate::GUI.with(|g| g.borrow().clone()) {
                gui.show_message(id);
            }
        });
    }
    // SAFETY: the callback is static and dispatched to the main queue.
    unsafe { thurn_notifications_init(open) };
}

pub(super) fn notify(
    _: &gtk::Application,
    key: &str,
    title: &str,
    body: &str,
    message: Option<i64>,
) {
    let (Ok(key), Ok(title), Ok(body)) =
        (CString::new(key), CString::new(title), CString::new(body))
    else {
        return;
    };
    // SAFETY: the bridge copies these UTF-8 strings before returning.
    unsafe {
        thurn_notify(
            key.as_ptr(),
            title.as_ptr(),
            body.as_ptr(),
            message.unwrap_or(0),
        )
    };
}
