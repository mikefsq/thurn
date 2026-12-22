//! Shared desktop menu, window actions and private calendar agenda.
//! Linux publishes it over D-Bus. macOS uses the Dock and an optional status item.
use super::{background::Action, *};
#[cfg(target_os = "macos")]
pub(crate) mod macos;
#[cfg(target_os = "linux")]
use glib::Variant;
#[cfg(target_os = "linux")]
use std::collections::HashMap;
use thurn_core::calendar::{self as cal, Tz};

#[cfg(target_os = "linux")]
const ITEM: &str = "/StatusNotifierItem";
#[cfg(target_os = "linux")]
const MENU: &str = "/Menu";
#[cfg(target_os = "linux")]
const SNI: &str = "org.kde.StatusNotifierItem";
#[cfg(target_os = "linux")]
const DBUSMENU: &str = "com.canonical.dbusmenu";
#[cfg(target_os = "linux")]
const WATCHER: &str = "org.kde.StatusNotifierWatcher";
#[cfg(target_os = "linux")]
const ICON: &str = "dev.thurn.Mail";

#[derive(Default)]
pub(super) struct Tray {
    #[cfg(target_os = "linux")]
    connection: RefCell<Option<gio::DBusConnection>>,
    #[cfg(target_os = "linux")]
    stop: RefCell<Option<Box<dyn FnOnce()>>>,
    #[cfg(target_os = "linux")]
    generation: Cell<u64>,
    #[cfg(target_os = "linux")]
    revision: Cell<u32>,
    #[cfg(target_os = "macos")]
    menu_bar: Cell<bool>,
    next_id: Cell<i32>,
    entries: RefCell<Vec<Entry>>,
    events: RefCell<Vec<EventLink>>,
    timer: RefCell<Option<glib::SourceId>>,
    calendar_version: Cell<u64>,
    watched: Cell<bool>,
}

#[derive(Clone, PartialEq)]
pub(super) struct EventLink {
    pub calendar: i64,
    pub uid: String,
    pub start: jiff::Timestamp,
    label: String,
}

#[derive(Clone, PartialEq)]
enum Target {
    Action(Action),
    Window(glib::WeakRef<gtk::Window>),
    Event(EventLink),
    Submenu,
    Separator,
    Empty,
}

#[derive(PartialEq)]
struct Entry {
    id: i32,
    parent: i32,
    label: String,
    target: Target,
}

#[cfg(target_os = "linux")]
type Props = HashMap<&'static str, Variant>;
#[cfg(target_os = "linux")]
type Layout = (i32, Props, Vec<Variant>);

#[cfg(target_os = "linux")]
impl Entry {
    fn props(&self) -> Props {
        let mut props = Props::new();
        if self.target == Target::Separator {
            props.insert("type", "separator".to_variant());
        } else {
            props.insert("label", self.label.replace('_', "__").to_variant());
            props.insert("enabled", (self.target != Target::Empty).to_variant());
            if self.target == Target::Submenu {
                props.insert("children-display", "submenu".to_variant());
            }
        }
        props
    }

    fn layout(&self, menu: &[Entry], depth: i32) -> Layout {
        let mut children = Vec::new();
        if depth != 0 && self.target == Target::Submenu {
            for child in menu.iter().filter(|e| e.parent == self.id) {
                children.push(child.layout(menu, depth.saturating_sub(1)).to_variant());
            }
        }
        (self.id, self.props(), children)
    }
}

#[cfg(target_os = "linux")]
// Uninstalled builds may have no theme icon. The tray protocol uses ARGB
// in network byte order, while GdkPixbuf stores RGBA.
fn pixmaps() -> Variant {
    let svg = glib::Bytes::from_static(include_bytes!("../../../packaging/dev.thurn.Mail.svg"));
    let stream = gio::MemoryInputStream::from_bytes(&svg);
    let mut images = Vec::new();
    if let Ok(icon) =
        gtk::gdk_pixbuf::Pixbuf::from_stream_at_scale(&stream, 48, 48, true, gio::Cancellable::NONE)
        && icon.has_alpha()
        && icon.rowstride() == icon.width() * 4
    {
        let mut bytes = icon.read_pixel_bytes().to_vec();
        for pixel in bytes.as_chunks_mut::<4>().0 {
            pixel.rotate_right(1);
        }
        images.push((icon.width(), icon.height(), bytes));
    }
    images.to_variant()
}

impl Tray {
    #[cfg(target_os = "linux")]
    pub fn configure(&self, gui: &Rc<Gui>) {
        self.disconnect();
        if !gui.background_enabled() {
            return;
        }
        let weak = gui.weak.clone();
        let generation = self.generation.get();
        glib::spawn_future_local(async move {
            let result = async {
                let address = gio::dbus_address_get_for_bus_sync(
                    gio::BusType::Session,
                    gio::Cancellable::NONE,
                )?;
                gio::DBusConnection::for_address_future(
                    &address,
                    gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                        | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
                    None,
                )
                .await
            }
            .await;
            let Some(g) = weak.upgrade() else { return };
            if g.tray.generation.get() != generation {
                return;
            }
            if let Err(e) = result.and_then(|bus| g.tray.register(&g, bus)) {
                log::warn!("Tray unavailable: {e}");
                g.tray.disconnect();
            }
        });
    }

    #[cfg(target_os = "linux")]
    fn disconnect(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.watched.set(false);
        self.cancel_events();
        self.events.borrow_mut().clear();
        self.entries.borrow_mut().clear();
        if let Some(stop) = self.stop.take() {
            stop();
        }
        if let Some(bus) = self.connection.take() {
            bus.close(gio::Cancellable::NONE, |_| {});
        }
    }

    #[cfg(target_os = "linux")]
    fn register(&self, gui: &Rc<Gui>, bus: gio::DBusConnection) -> Result<(), glib::Error> {
        let xml = gio::DBusNodeInfo::for_xml(include_str!("tray.xml"))?;
        let weak = gui.weak.clone();
        let icon = pixmaps();
        bus.register_object(ITEM, &xml.lookup_interface(SNI).unwrap())
            .property(move |_, _, _, _, name| match name {
                "Id" | "IconName" => ICON.to_variant(),
                "Category" => "Communications".to_variant(),
                "Status" => "Active".to_variant(),
                "Title" => "Thurn".to_variant(),
                "Menu" => glib::variant::ObjectPath::try_from(MENU)
                    .unwrap()
                    .to_variant(),
                "ItemIsMenu" => false.to_variant(),
                "WindowId" => 0i32.to_variant(),
                "IconPixmap" => icon.clone(),
                "ToolTip" => (ICON, Vec::<(i32, i32, Vec<u8>)>::new(), "Thurn", "").to_variant(),
                _ => unreachable!(),
            })
            .method_call(move |_, _, _, _, name, _, reply| {
                reply.return_value(None);
                if name == "Activate"
                    && let Some(g) = weak.upgrade()
                {
                    g.window.present();
                }
            })
            .build()?;
        let weak = gui.weak.clone();
        bus.register_object(MENU, &xml.lookup_interface(DBUSMENU).unwrap())
            .property(|_, _, _, _, name| match name {
                "Version" => 4u32.to_variant(),
                "TextDirection" => "ltr".to_variant(),
                "Status" => "normal".to_variant(),
                "IconThemePath" => Vec::<String>::new().to_variant(),
                _ => unreachable!(),
            })
            .method_call(move |_, _, _, _, name, params, reply| {
                match weak.upgrade().and_then(|g| g.tray.call(&g, name, &params)) {
                    Some(output) => reply.return_value(Some(&output)),
                    None => reply.return_dbus_error(
                        "com.canonical.dbusmenu.Error.InvalidMenuitem",
                        "Unknown menu item",
                    ),
                }
            })
            .build()?;
        self.connection.replace(Some(bus.clone()));
        self.update(gui);
        let online = gui.weak.clone();
        let offline = gui.weak.clone();
        let watch = gio::bus_watch_name_on_connection(
            &bus,
            WATCHER,
            gio::BusNameWatcherFlags::NONE,
            move |bus, _, owner| {
                if let Some(g) = online.upgrade() {
                    g.tray.watched.set(true);
                    g.tray.refresh_events(&g);
                }
                bus.call(
                    Some(owner),
                    "/StatusNotifierWatcher",
                    WATCHER,
                    "RegisterStatusNotifierItem",
                    Some(&(ITEM,).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    5000,
                    gio::Cancellable::NONE,
                    |result| {
                        if let Err(e) = result {
                            log::warn!("Could not register tray icon: {e}");
                        }
                    },
                );
            },
            move |_, _| {
                if let Some(g) = offline.upgrade() {
                    g.tray.watched.set(false);
                    g.tray.cancel_events();
                    g.tray.events.borrow_mut().clear();
                }
            },
        );
        self.stop
            .replace(Some(Box::new(move || gio::bus_unwatch_name(watch))));
        Ok(())
    }

    pub fn update(&self, g: &Gui) {
        #[cfg(target_os = "macos")]
        if !self.watched.get() || g.quitting.get() {
            return;
        }
        #[cfg(target_os = "linux")]
        let Some(bus) = self.connection.borrow().clone() else {
            return;
        };
        let Some(app) = g.window.application() else {
            return;
        };
        let old = self.entries.borrow();
        let mut menu = vec![];
        // Never reuse a removed window or event ID for a different target.
        let mut add = |id, parent, label: &str, target| {
            let id = if id != 0 || parent < 0 {
                id
            } else {
                old.iter()
                    .find(|e| e.parent == parent && e.target == target)
                    .map(|e| e.id)
                    .unwrap_or_else(|| {
                        let next = self.next_id.get().max(100) + 1;
                        self.next_id.set(next);
                        next
                    })
            };
            menu.push(Entry {
                id,
                parent,
                label: label.chars().filter(|c| !c.is_control()).take(90).collect(),
                target,
            });
        };
        add(0, -1, "", Target::Submenu);
        let cfg = g.cfg();
        let prefs = &cfg.view;
        let count = if prefs.unread_badge { g.folders.inbox_unread() } else { 0 };
        let mail = if count > 0 {
            format!("Mail ({count})")
        } else {
            "Mail".into()
        };
        add(1, 0, &mail, Target::Action(Action::Mail));
        add(2, 0, "Calendar", Target::Action(Action::Calendar));
        add(30, 0, "Tasks", Target::Action(Action::Tasks));
        add(3, 0, "Contacts", Target::Action(Action::Contacts));
        add(4, 0, "", Target::Separator);
        add(5, 0, "New Message…", Target::Action(Action::Compose));
        add(6, 0, "New Event…", Target::Action(Action::Event));
        add(31, 0, "New Task…", Target::Action(Action::NewTask));
        add(7, 0, "New Contact…", Target::Action(Action::Contact));
        let windows: Vec<_> = app
            .windows()
            .into_iter()
            .filter(|w| w.is_visible())
            .collect();
        if !windows.is_empty() || prefs.tray_events {
            add(8, 0, "", Target::Separator);
        }
        if !windows.is_empty() {
            add(9, 0, "Open Windows", Target::Submenu);
            for w in windows {
                add(
                    0,
                    9,
                    w.title().as_deref().unwrap_or("Thurn"),
                    Target::Window(w.downgrade()),
                );
            }
        }
        if prefs.tray_events {
            add(10, 0, "Upcoming Events", Target::Submenu);
            if self.events.borrow().is_empty() {
                add(11, 10, "No events in the next 24 hours", Target::Empty);
            }
            for e in self.events.borrow().iter() {
                add(0, 10, &e.label, Target::Event(e.clone()));
            }
        }
        add(12, 0, "", Target::Separator);
        add(13, 0, "Sync Now", Target::Action(Action::Sync));
        add(14, 0, "Settings…", Target::Action(Action::Settings));
        #[cfg(target_os = "linux")]
        add(15, 0, "Quit", Target::Action(Action::Quit));
        #[cfg(target_os = "macos")]
        let visibility_changed = self.menu_bar.replace(prefs.macos_menu_bar) != prefs.macos_menu_bar;
        #[cfg(target_os = "linux")]
        let visibility_changed = false;
        if *old == menu && !visibility_changed {
            return;
        }
        drop(old);
        self.entries.replace(menu);
        #[cfg(target_os = "macos")]
        macos::publish(&self.entries.borrow(), self.menu_bar.get(), count);
        #[cfg(target_os = "linux")]
        {
            let version = self.revision.get().wrapping_add(1);
            self.revision.set(version);
            let _ = bus.emit_signal(
                None,
                MENU,
                DBUSMENU,
                "LayoutUpdated",
                Some(&(version, 0i32).to_variant()),
            );
        }
    }

    #[cfg(target_os = "linux")]
    fn call(&self, g: &Gui, name: &str, args: &Variant) -> Option<Variant> {
        let menu = self.entries.borrow();
        let find = |id| menu.iter().find(|e| e.id == id);
        let event = |id, kind: &str| {
            let Some(entry) = find(id) else { return false };
            if kind == "clicked" {
                Self::dispatch(g, entry.target.clone());
            }
            true
        };
        Some(match name {
            "GetLayout" => {
                let root = find(args.child_get::<i32>(0))?;
                (self.revision.get(), root.layout(&menu, args.child_get(1))).to_variant()
            }
            "GetGroupProperties" => {
                let ids = args.child_get::<Vec<i32>>(0);
                let rows: Vec<_> = menu
                    .iter()
                    .filter(|e| ids.is_empty() || ids.contains(&e.id))
                    .map(|e| (e.id, e.props()))
                    .collect();
                (rows,).to_variant()
            }
            "GetProperty" => {
                let props = find(args.child_get(0))?.props();
                (props.get(args.child_get::<String>(1).as_str())?,).to_variant()
            }
            "AboutToShow" => (false,).to_variant(),
            "AboutToShowGroup" => (Vec::<i32>::new(), Vec::<i32>::new()).to_variant(),
            "Event" => {
                event(args.child_get(0), &args.child_get::<String>(1));
                ().to_variant()
            }
            "EventGroup" => {
                let errors: Vec<_> = args
                    .child_get::<Vec<(i32, String, Variant, u32)>>(0)
                    .into_iter()
                    .filter_map(|(id, kind, _, _)| (!event(id, &kind)).then_some(id))
                    .collect();
                (errors,).to_variant()
            }
            _ => return None,
        })
    }

    fn dispatch(g: &Gui, target: Target) {
        let weak = g.weak.clone();
        glib::idle_add_local_once(move || {
            let Some(g) = weak.upgrade() else { return };
            match target {
                Target::Action(action) => g.launch(action),
                Target::Window(w) => {
                    if let Some(w) = w.upgrade() {
                        w.present();
                    }
                }
                Target::Event(e) => g.calendar_window().show_occurrence(e.calendar, &e.uid, e.start),
                _ => {}
            }
        });
    }

    fn cancel_events(&self) {
        self.calendar_version
            .set(self.calendar_version.get().wrapping_add(1));
        if let Some(timer) = self.timer.take() {
            timer.remove();
        }
    }

    pub fn refresh_events(&self, g: &Gui) {
        self.cancel_events();
        #[cfg(target_os = "linux")]
        if self.connection.borrow().is_none() {
            return;
        }
        #[cfg(target_os = "macos")]
        if !self.watched.get() {
            return;
        }
        // Drop titles immediately, before the asynchronous agenda refresh.
        if g.cfg().calendar.private_reminders {
            self.events.borrow_mut().clear();
        }
        self.update(g);
        if !g.cfg().view.tray_events || !self.watched.get() {
            self.events.borrow_mut().clear();
            return;
        }
        self.schedule(g, Duration::from_millis(300));
    }

    fn schedule(&self, g: &Gui, delay: Duration) {
        let weak = g.weak.clone();
        let version = self.calendar_version.get();
        self.timer
            .replace(Some(glib::timeout_add_local_once(delay, move || {
                let Some(g) = weak.upgrade() else { return };
                g.tray.timer.take();
                let (paths, cfg) = (g.paths.clone(), g.cfg());
                glib::spawn_future_local(async move {
                    let result = gio::spawn_blocking(move || upcoming(&paths, &cfg)).await;
                    let Some(g) = weak.upgrade() else { return };
                    if g.tray.calendar_version.get() != version {
                        return;
                    }
                    let (events, delay) = match result {
                        Ok(Ok(v)) => v,
                        _ => (vec![], Duration::from_secs(300)),
                    };
                    g.tray.events.replace(events);
                    g.tray.update(&g);
                    g.tray.schedule(&g, delay);
                });
            })));
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.disconnect();
    }
}

fn upcoming(paths: &Paths, cfg: &Config) -> anyhow::Result<(Vec<EventLink>, Duration)> {
    let db = Store::open_reader(paths)?;
    let calendars = cal::visible_calendars(&db, cfg)?;
    let now = jiff::Timestamp::now();
    let from = Tz::LOCAL.display(now);
    // Look ahead another day to wake only when the menu needs to change.
    let until = Tz::LOCAL.display(now + jiff::SignedDuration::from_hours(48));
    let objects = cal::lookup(&db, &calendars, cal::Lookup::Range(from, until))?;
    let mut next = 86400;
    let mut links = Vec::new();
    for o in cal::agenda(&objects, &calendars, cfg, from, until) {
        let seconds = o.start.instant.as_second() - now.as_second();
        if seconds <= 0 {
            continue;
        }
        if seconds > 86400 {
            next = next.min(seconds - 86400);
            break;
        }
        next = next.min(seconds);
        let pattern = if o.all_day {
            "%a · All day"
        } else if cfg.calendar.twelve_hour() {
            "%a %-I:%M %p"
        } else {
            "%a %H:%M"
        };
        let title = if o.private || cfg.calendar.private_reminders {
            "Private event"
        } else {
            &o.summary
        };
        links.push(EventLink {
            calendar: o.calendar,
            uid: o.uid,
            start: o.start.instant,
            label: format!("{} · {title}", o.start.strftime(pattern)),
        });
        if links.len() == 5 {
            break;
        }
    }
    Ok((links, Duration::from_secs(next as u64)))
}

#[test]
fn upcoming_events_filter_and_limit() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("thurn-agenda-test-{}", std::process::id()));
    std::fs::create_dir(&dir)?;
    let paths = Paths {
        config_file: dir.join("config.toml"),
        data_dir: dir.clone(),
    };
    let cfg = Config::load_for_setup(&paths.config_file)?;
    let store = Store::open(&paths)?;
    let id = store.upsert_calendar(
        thurn_core::config::LOCAL_PIM,
        "local:1",
        "Local",
        "",
        false,
        false,
    )?;
    let now = jiff::Timestamp::now();
    for n in [26, 1, 2, 8, 7, 6, 5, 4, 3] {
        let time = now + jiff::SignedDuration::from_hours(n);
        // A rescheduled occurrence can omit the series' privacy setting.
        let moved = format!(
            "CLASS:CONFIDENTIAL\r\nRRULE:FREQ=DAILY;COUNT=2\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:event3\r\nSUMMARY:Rescheduled\r\nRECURRENCE-ID:{}\r\nDTSTART:{}\r\nDURATION:PT1H\r\n",
            time.strftime("%Y%m%dT%H%M%SZ"),
            (time + jiff::SignedDuration::from_mins(15)).strftime("%Y%m%dT%H%M%SZ")
        );
        let extra = match n {
            1 => "STATUS:CANCELLED\r\n",
            2 => "CLASS:PRIVATE\r\n",
            3 => &moved,
            _ => "",
        };
        let raw = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:event{n}\r\nSUMMARY:Meeting {n}\r\nDTSTART:{}\r\nDURATION:PT1H\r\n{extra}END:VEVENT\r\nEND:VCALENDAR\r\n",
            time.strftime("%Y%m%dT%H%M%SZ")
        );
        store.transaction(|s| s.put_event(id, &format!("e{n}"), "v1", &raw))?;
        if n == 2 {
            let (events, _) = upcoming(&paths, &cfg)?;
            assert_eq!(events.len(), 1);
            assert!(events[0].label.ends_with("Private event"));
        }
    }
    let (events, _) = upcoming(&paths, &cfg)?;
    assert!(events[1].label.ends_with("Private event"));
    assert_eq!(
        events.iter().map(|e| e.uid.as_str()).collect::<Vec<_>>(),
        ["event2", "event3", "event4", "event5", "event6"]
    );
    assert!(events[2].label.ends_with("Meeting 4"));
    let mut cfg = cfg;
    cfg.calendar.private_reminders = true;
    let (redacted, _) = upcoming(&paths, &cfg)?;
    assert_eq!(events.len(), redacted.len());
    assert!(redacted.iter().all(|e| e.label.ends_with("Private event")));
    drop(store);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
