//! Pause remote work on disconnect or suspend. Readiness after resume can lag behind the lid.
use crate::Gui;
use gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

pub(crate) struct Connectivity {
    pub indicator: gtk::Label,
    pub sign_in: gtk::ListBox,
    // Independent of the status line and the clearable Activity history.
    blocked: RefCell<std::collections::HashSet<String>>,
    monitor: gio::NetworkMonitor,
    sleeping: Cell<bool>,
    restoring: RefCell<Option<glib::SourceId>>,
    sleep_subscription: RefCell<Option<gio::SignalSubscription>>,
}

fn available(monitor: &gio::NetworkMonitor) -> bool {
    monitor.is_network_available() && monitor.connectivity() != gio::NetworkConnectivity::Portal
}

impl Connectivity {
    pub fn new() -> Self {
        let monitor = gio::NetworkMonitor::default();
        let online = available(&monitor);
        let indicator = gtk::Label::builder()
            .label("Offline")
            .visible(!online)
            .tooltip_text("Sync will resume when the network reconnects")
            .build();
        Self {
            indicator,
            sign_in: gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None)
                .css_classes(["banner", "warn"]).visible(false).build(),
            blocked: Default::default(),
            monitor,
            sleeping: Cell::new(false),
            restoring: Default::default(),
            sleep_subscription: Default::default(),
        }
    }
}

impl Connectivity {
    pub fn available(&self) -> bool { available(&self.monitor) }
}

impl Gui {
    pub(crate) fn mail_sign_in_needed(&self, key: &str, needed: bool) {
        let mut blocked = self.connectivity.blocked.borrow_mut();
        let changed = if needed { blocked.insert(key.to_owned()) } else { blocked.remove(key) };
        drop(blocked);
        if changed { self.refresh_sign_in_banner(); }
    }

    pub(crate) fn refresh_sign_in_banner(&self) {
        use crate::settings::Settings;
        let cfg = self.cfg();
        let mut blocked = self.connectivity.blocked.borrow_mut();
        blocked.retain(|k| cfg.account(k).is_ok_and(|a| a.mail_enabled));
        let list = &self.connectivity.sign_in;
        list.remove_all();
        list.set_visible(!blocked.is_empty());
        for a in cfg.mail_accounts().filter(|a| blocked.contains(&a.name)) {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.append(&gtk::Image::from_icon_name("dialog-warning-symbolic"));
            let (oauth, hint) = match a.mail_oauth() {
                Some(_) if thurn_core::oauth::missing_registration(a) =>
                    (false, "Enter OAuth credentials under Servers → Sign-in."),
                Some(_) => (true, "Sign in again to receive new mail."),
                None => (false, "Check your sign-in settings."),
            };
            let message = format!("Mail isn’t syncing for {}. {hint}", a.label());
            row.append(&gtk::Label::builder().label(&message).tooltip_text(&message).xalign(0.)
                .ellipsize(gtk::pango::EllipsizeMode::End).hexpand(true).build());
            let action = gtk::Button::with_label(if oauth { "Sign In Again…" } else { "Account Settings…" });
            let (weak, key) = (self.weak.clone(), a.name.clone());
            action.connect_clicked(move |_| {
                let Some(g) = weak.upgrade() else { return };
                Settings::repair_connection(&g, key.clone(), oauth);
            });
            row.append(&action);
            list.append(&gtk::ListBoxRow::builder().activatable(false).selectable(false).child(&row).build());
        }
    }

    pub(crate) fn watch_network(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.connectivity
            .monitor
            .connect_network_changed(move |_, _| {
                if let Some(g) = weak.upgrade() {
                    g.network_changed();
                }
            });
        let weak = Rc::downgrade(self);
        self.connectivity
            .monitor
            .connect_connectivity_notify(move |_| {
                if let Some(g) = weak.upgrade() {
                    g.network_changed();
                }
            });
        let weak = Rc::downgrade(self);
        gio::bus_get(gio::BusType::System, gio::Cancellable::NONE, move |bus| {
            let (Ok(bus), Some(gui)) = (bus, weak.upgrade()) else {
                return;
            };
            let subscription = bus.subscribe_to_signal(
                Some("org.freedesktop.login1"),
                Some("org.freedesktop.login1.Manager"),
                Some("PrepareForSleep"),
                Some("/org/freedesktop/login1"),
                None,
                gio::DBusSignalFlags::NONE,
                move |signal| {
                    if let Some(g) = weak.upgrade()
                        && let Some((sleeping,)) = signal.parameters.get::<(bool,)>()
                    {
                        g.connectivity.sleeping.set(sleeping);
                        if !sleeping { g.refresh_reminders(); }
                        g.network_changed();
                    }
                },
            );
            gui.connectivity
                .sleep_subscription
                .replace(Some(subscription));
        });
        self.network_changed();
    }

    fn network_changed(self: &Rc<Self>) {
        let c = &self.connectivity;
        if c.sleeping.get() || !available(&c.monitor) {
            if let Some(timer) = c.restoring.take() {
                timer.remove();
            }
            self.apply_network(false);
        } else if !self.network.online() && c.restoring.borrow().is_none() {
            let weak = Rc::downgrade(self);
            c.restoring.replace(Some(glib::timeout_add_local_once(
                Duration::from_secs(2),
                move || {
                    if let Some(g) = weak.upgrade() {
                        g.connectivity.restoring.take();
                        if !g.connectivity.sleeping.get() && available(&g.connectivity.monitor) {
                            g.apply_network(true);
                        }
                    }
                },
            )));
        }
    }

    fn apply_network(self: &Rc<Self>, online: bool) {
        if !self.network.set_online(online) {
            return;
        }
        self.connectivity.indicator.set_visible(!online);
        self.record_activity(
            if online {
                "Network connected"
            } else {
                "Network disconnected"
            },
            false,
        );
        if online {
            self.invite_check_due.set(true);
            self.contact_sync.request();
            self.calendar_sync.request();
        }
        if let Some((id, _)) = self.shown.get()
            && self.needs_network_body(id)
        {
            self.show_selected_again();
        }
        for window in self
            .windows.messages
            .borrow()
            .iter()
            .filter_map(std::rc::Weak::upgrade)
        {
            if self.needs_network_body(window.id()) {
                window.body_ready(self, window.id());
            }
        }
    }

    fn needs_network_body(&self, id: i64) -> bool {
        id >= 0
            && (self.store.file_path(id).ok().flatten().is_none()
                || self.store.is_partial(id).unwrap_or(false))
    }
}
