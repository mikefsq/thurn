//! AppKit integration. GTK owns the main thread and application lifecycle.
use gtk::{gio, glib, prelude::*};
use std::{
    ffi::{CString, c_char},
    rc::Rc,
};

const SKIPPED_FRAME: &str = "gdk_frame_timings_presented() called on skipped frame.";

fn skipped_frame_warning(level: glib::LogLevel, fields: &[glib::LogField<'_>]) -> bool {
    level == glib::LogLevel::Warning
        && fields.iter().any(|f| f.key() == "GLIB_DOMAIN" && f.value_str() == Some("Gdk"))
        && fields.iter().any(|f| f.key() == "MESSAGE" && f.value_str() == Some(SKIPPED_FRAME))
}

#[test]
fn only_gdk_skipped_frame_warnings_go_to_debug() {
    use glib::{LogField, LogLevel, gstr};
    let matches = |level, domain: &[u8], message: &[u8]| {
        skipped_frame_warning(level, &[
            LogField::new(gstr!("MESSAGE"), message),
            LogField::new(gstr!("GLIB_DOMAIN"), domain),
        ])
    };
    assert!(matches(LogLevel::Warning, b"Gdk", SKIPPED_FRAME.as_bytes()));
    assert!(!matches(LogLevel::Critical, b"Gdk", SKIPPED_FRAME.as_bytes()));
    assert!(!matches(LogLevel::Warning, b"Gtk", SKIPPED_FRAME.as_bytes()));
    assert!(!matches(LogLevel::Warning, b"Gdk", b"gdk_frame_timings_presented() called on discarded frame."));
}

// This GTK backend thaws on every show but only freezes on construction.
// Recreate the native surface after hiding a reusable popup or Mail window.
pub(super) fn needs_surface_reset() -> bool {
    gtk::minor_version() == 24 && gtk::micro_version() <= 2
}

pub(super) fn install_frame_workarounds() {
    use glib::{gobject_ffi as ffi, translate::*};

    if !needs_surface_reset() {
        return;
    }
    unsafe extern "C" fn hidden(
        _: *mut ffi::GSignalInvocationHint,
        _: u32,
        values: *const ffi::GValue,
        _: glib::ffi::gpointer,
    ) -> glib::ffi::gboolean {
        // SAFETY: GtkWidget::hide holds its instance (the first value) alive
        // throughout the signal. The class handler has already unmapped it.
        let widget: Borrowed<gtk::Widget> = unsafe {
            from_glib_borrow(ffi::g_value_get_object(values).cast::<gtk::ffi::GtkWidget>())
        };
        if widget.is_realized() && !widget.get_visible() && !widget.is_mapped()
            && let Some(native) = widget.downcast_ref::<gtk::Native>()
            && native.surface().is_some_and(|s| s.is::<gtk::gdk::Popup>())
        {
            widget.unrealize();
        }
        glib::ffi::GTRUE
    }

    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        // The macOS display link can report presentation after GTK has
        // skipped an empty frame. Preserve explicit fatal-warning debugging.
        if !std::env::var("G_DEBUG").is_ok_and(|v| v.contains("fatal-warnings")) {
            glib::log_set_writer_func(|level, fields| {
                if skipped_frame_warning(level, fields) {
                    log::debug!(target: "Gdk", "{SKIPPED_FRAME}");
                    glib::LogWriterOutput::Handled
                } else {
                    glib::log_writer_default(level, fields)
                }
            });
        }
        // Initialize the class before looking up its signal.
        let _class = glib::Class::<gtk::Widget>::from_type(gtk::Widget::static_type());
        // SAFETY: the hook takes no user data and lives for the entire process.
        unsafe {
            let id = ffi::g_signal_lookup(c"hide".as_ptr(), gtk::Widget::static_type().into_glib());
            ffi::g_signal_add_emission_hook(id, 0, Some(hidden), std::ptr::null_mut(), None);
        }
    });
}

/// Configure only the distributable app. A local Homebrew build has no
/// loader template and continues to use its installed GTK resources.
pub(super) fn bundle_resources() -> anyhow::Result<()> {
    use std::{env, fs, io::Write};

    let exe = env::current_exe()?;
    let Some(contents) = exe.parent().and_then(|p| p.parent()) else {
        return Ok(());
    };
    let resources = contents.join("Resources");
    let template = resources.join("loaders.cache.in");
    if !template.is_file() {
        return Ok(());
    }

    // GdkPixbuf expects absolute, quoted filenames. Finder can move or
    // translocate the application, so resolve them at startup off-bundle.
    let plugins = contents.join("PlugIns");
    let path = plugins
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Invalid bundle path"))?
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r");
    let cache = fs::read_to_string(template)?.replace("@PLUGINS@", &path);
    let (fd, file) = gtk::glib::file_open_tmp(Some("thurn-loaders-XXXXXX"))?;
    let result = fs::File::from(fd).write_all(cache.as_bytes());
    if result.is_ok() {
        // SAFETY: main calls this before starting GTK or worker threads.
        unsafe {
            env::set_var("XDG_DATA_DIRS", resources.join("share"));
            env::set_var(
                "GSETTINGS_SCHEMA_DIR",
                resources.join("share/glib-2.0/schemas"),
            );
            env::set_var("FONTCONFIG_FILE", resources.join("fonts.conf"));
            env::set_var("GDK_PIXBUF_MODULE_FILE", &file);
        }
        // The registry reads the cache once and retains its module paths.
        let _ = gtk::gdk_pixbuf::Pixbuf::formats();
    }
    fs::remove_file(file)?;
    Ok(result?)
}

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
                gui.open_notification(id);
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
