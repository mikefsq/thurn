//! Plasma's task manager listens for Unity LauncherEntry updates.
use gtk::{gio, prelude::*};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

const LAUNCHER: &str = "com.canonical.Unity";
const INTERFACE: &str = "com.canonical.Unity.LauncherEntry";
const ICON: &str = "application://dev.thurn.Mail.desktop";

#[derive(Default)]
pub(super) struct Badge {
    count: Cell<i64>,
    launcher: RefCell<Option<gio::DBusConnection>>,
}

impl Badge {
    pub fn new(app: &gtk::Application) -> Rc<Self> {
        let badge = Rc::new(Self::default());
        // Demo windows and independent test profiles must leave the main icon alone.
        if !app.flags().contains(gio::ApplicationFlags::NON_UNIQUE)
            && let Some(bus) = app.dbus_connection()
        {
            badge.watch(app.upcast_ref(), &bus);
        }
        badge
    }

    fn watch(self: &Rc<Self>, app: &gio::Application, bus: &gio::DBusConnection) {
        let (online, offline) = (self.clone(), self.clone());
        let watch = gio::bus_watch_name_on_connection(
            bus,
            LAUNCHER,
            gio::BusNameWatcherFlags::NONE,
            move |bus, _, _| {
                // Replay the latest value if Plasma started after us or restarted.
                online.launcher.replace(Some(bus));
                if online.count.get() > 0 {
                    online.publish();
                }
            },
            move |_, _| {
                offline.launcher.take();
            },
        );
        let watch = Cell::new(Some(watch));
        let badge = self.clone();
        app.connect_shutdown(move |_| {
            if let Some(id) = watch.take() {
                gio::bus_unwatch_name(id);
            }
            badge.update(false, 0);
            badge.launcher.take();
        });
    }

    pub fn update(&self, enabled: bool, unread: i64) {
        let count = if enabled { unread.max(0) } else { 0 };
        if self.count.replace(count) != count {
            self.publish();
        }
    }

    #[cfg(test)]
    pub fn count(&self) -> i64 {
        self.count.get()
    }

    fn publish(&self) {
        let Some(bus) = self.launcher.borrow().as_ref().cloned() else {
            return;
        };
        let count = self.count.get();
        let props = HashMap::from([
            ("count", count.to_variant()),
            ("count-visible", (count > 0).to_variant()),
        ]);
        // Send only the count, directly to the launcher on the session bus.
        if let Err(e) = bus.emit_signal(
            Some(LAUNCHER),
            "/dev/thurn/Mail",
            INTERFACE,
            "Update",
            Some(&(ICON, props).to_variant()),
        ) {
            log::debug!("Could not update the unread badge: {e}");
        }
    }
}
