//! AppKit copies the labels and retains numeric IDs only. A menu can outlive
//! a window or calendar refresh, so look up the current target on selection.
use super::*;
use std::ffi::{CString, c_char};

#[repr(C)]
struct MenuItem {
    id: i32,
    parent: i32,
    label: *const c_char,
    submenu: bool,
    disabled: bool,
    foreground: bool,
}

unsafe extern "C" {
    fn thurn_menus_update(
        items: *const MenuItem,
        len: usize,
        status: bool,
        unread: i64,
        select: extern "C" fn(i32),
    );
    fn thurn_menus_remove();
}

impl Tray {
    pub(crate) fn configure(&self, gui: &Rc<Gui>) {
        let Some(app) = gui.window.application() else {
            return;
        };
        if app.flags().contains(gio::ApplicationFlags::NON_UNIQUE) {
            return;
        }
        // Restore GTK's delegate before it tears down the application.
        let weak = gui.weak.clone();
        app.connect_shutdown(move |_| {
            if let Some(g) = weak.upgrade() {
                g.tray.disconnect();
            }
        });
        self.watched.set(true);
        self.refresh_events(gui);
    }

    pub(super) fn disconnect(&self) {
        if self.watched.replace(false) {
            self.cancel_events();
            // SAFETY: the GUI and its menus are owned by the main thread.
            unsafe { thurn_menus_remove() };
        }
    }
}

extern "C" fn select(id: i32) {
    if let Some(g) = GUI.with(|gui| gui.borrow().clone())
        && !g.quitting.get()
        && let Some(entry) = g.tray.entries.borrow().iter().find(|entry| entry.id == id)
    {
        Tray::dispatch(&g, entry.target.clone());
    }
}

pub(super) fn publish(entries: &[Entry], status: bool, unread: i64) {
    // The first entry is the implicit root. Only separators have a null label.
    let labels: Vec<_> = entries
        .iter()
        .skip(1)
        .map(|e| CString::new(e.label.as_str()).expect("menu labels exclude control characters"))
        .collect();
    let items: Vec<_> = entries
        .iter()
        .skip(1)
        .zip(&labels)
        .map(|(e, label)| MenuItem {
            id: e.id,
            parent: e.parent,
            label: if e.target == Target::Separator {
                std::ptr::null()
            } else {
                label.as_ptr()
            },
            submenu: e.target == Target::Submenu,
            disabled: e.target == Target::Empty,
            foreground: e.target != Target::Action(Action::Sync),
        })
        .collect();
    // SAFETY: AppKit consumes the array and copies all strings synchronously
    // on the GTK main thread. Only the static function pointer escapes.
    unsafe { thurn_menus_update(items.as_ptr(), items.len(), status, unread, select) };
}

#[test]
#[ignore = "requires AppKit on the main thread and an empty THURN_HOME"]
fn dock_actions_and_background_lifetime() -> anyhow::Result<()> {
    run_dock_actions_and_background_lifetime()
}

#[cfg(test)]
pub(crate) fn run_dock_actions_and_background_lifetime() -> anyhow::Result<()> {
    let (app, g, ..) = crate::live::tests::test_mailboxes()?;
    let mut prefs = (*g.cfg()).clone();
    assert!(g.background_enabled());
    assert!(!prefs.view.macos_menu_bar && !prefs.view.tray_events);
    let menu_id = |action| {
        g.tray
            .entries
            .borrow()
            .iter()
            .find(|e| e.target == Target::Action(action))
            .unwrap()
            .id
    };
    let mail = menu_id(Action::Mail);
    let has_agenda = || {
        g.tray
            .entries
            .borrow()
            .iter()
            .any(|e| e.label == "Upcoming Events")
    };
    assert!(!has_agenda());
    g.window.close();
    assert!(!g.window.is_visible() && !g.quitting.get());
    select(mail);
    crate::live::tests::wait(|| g.window.is_visible());
    prefs.view.macos_menu_bar = true;
    prefs.view.tray_events = true;
    g.apply_settings(prefs.clone(), false);
    assert!(g.tray.menu_bar.get() && has_agenda());
    g.window.close();
    prefs.view.macos_menu_bar = false;
    prefs.view.tray_events = false;
    prefs.view.background = false;
    g.apply_settings(prefs, false);
    assert!(g.window.is_visible());
    assert!(!g.tray.menu_bar.get() && !has_agenda());
    assert_eq!(menu_id(Action::Mail), mail);
    assert!(app.has_action("minimize"));
    g.window.close();
    assert!(g.quitting.get());
    Ok(())
}
