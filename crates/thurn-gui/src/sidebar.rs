//! A transient overlay. Keep editors in their own windows and load only the
//! active tab from local data. Late results cannot replace another selection.
use super::*;
use jiff::{ToSpan, civil::Date};
use thurn_core::{
    addressbook as ab,
    calendar::{self as cal, Tz},
};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Tab {
    Calendar,
    Contacts,
    Files,
}
use Tab::*;

const TABS: [(Tab, &str, &str); 3] = [
    (Calendar, "x-office-calendar-symbolic", "Calendar"),
    (Contacts, "x-office-address-book-symbolic", "Contacts"),
    (Files, "mail-attachment-symbolic", "Attachments"),
];

pub(super) struct Sidebar {
    panel: gtk::Box,
    buttons: Vec<gtk::Button>,
    tabs: Vec<gtk::Button>,
    title: gtk::Label,
    close: gtk::Button,
    open: gtk::Button,
    add: gtk::Button,
    today: gtk::Button,
    month: gtk::Calendar,
    calendars: gtk::DropDown,
    ids: RefCell<Vec<i64>>,
    search: gtk::SearchEntry,
    results: gtk::Box,
    active: Cell<Option<Tab>>,
    previous: glib::WeakRef<gtk::Widget>,
    generation: Cell<u64>,
    updating: Cell<bool>,
    pending: RefCell<Option<glib::SourceId>>,
}

fn icon(name: &str, tip: &str) -> gtk::Button {
    let button = gtk::Button::builder()
        .icon_name(name)
        .tooltip_text(tip)
        .css_classes(["flat"])
        .focus_on_click(false)
        .build();
    button.update_property(&[gtk::accessible::Property::Label(tip)]);
    button
}

fn note(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .css_classes(["dim-label"])
        .build()
}

impl Sidebar {
    pub fn new(toolbar: &gtk::Box, area: &gtk::Overlay) -> Self {
        toolbar.append(&gtk::Box::builder().hexpand(true).build());
        let panel = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .halign(gtk::Align::End)
            .visible(false)
            .css_classes(["background", "frame"])
            .build();
        area.add_overlay(&panel);
        area.set_clip_overlay(&panel, true);
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        let title = gtk::Label::builder()
            .xalign(0.)
            .hexpand(true)
            .margin_start(10)
            .css_classes(["heading"])
            .build();
        top.append(&title);
        let mut buttons = vec![];
        let mut tabs = vec![];
        for (tab, name, label) in TABS {
            if tab != Files {
                let b = icon(name, label);
                toolbar.append(&b);
                buttons.push(b);
            }
            let b = icon(name, label);
            top.append(&b);
            tabs.push(b);
        }
        let close = icon("window-close-symbolic", "Close sidebar (Esc)");
        top.append(&close);
        panel.append(&top);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 5);
        let today = gtk::Button::with_label("Today");
        let add = gtk::Button::new();
        let open = gtk::Button::with_label("Open in Window");
        for button in [&today, &add, &open] {
            actions.append(button);
        }
        let month = gtk::Calendar::new();
        let calendars = gtk::DropDown::from_strings(&["All calendars"]);
        let search = gtk::SearchEntry::new();
        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(7)
            .margin_start(10)
            .margin_end(10)
            .margin_bottom(10)
            .build();
        let results = gtk::Box::new(gtk::Orientation::Vertical, 4);
        body.append(&month);
        body.append(&calendars);
        body.append(&search);
        body.append(&results);
        let scroll = gtk::ScrolledWindow::builder()
            .child(&body)
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        panel.append(&scroll);
        actions.set_margin_start(10);
        actions.set_margin_end(10);
        actions.set_margin_bottom(8);
        panel.append(&actions);
        Self {
            panel,
            buttons,
            tabs,
            title,
            close,
            open,
            add,
            today,
            month,
            calendars,
            ids: Default::default(),
            search,
            results,
            active: Cell::new(None),
            previous: Default::default(),
            generation: Cell::new(0),
            updating: Cell::new(false),
            pending: Default::default(),
        }
    }

    pub fn search_empty(&self) -> bool {
        self.active.get() == Some(Contacts) && self.search.text().is_empty()
    }

    fn filter(&self) -> Option<i64> {
        let index = self.calendars.selected().checked_sub(1)?;
        self.ids.borrow().get(index as usize).copied()
    }

    fn date(&self) -> Date {
        let dt = self.month.date();
        Date::new(dt.year() as i16, dt.month() as i8, dt.day_of_month() as i8)
            .unwrap_or_else(|_| Tz::LOCAL.now().date())
    }

    fn dismiss(&self) {
        self.active.set(None);
        self.cancel();
        self.panel.set_visible(false);
        for b in self.buttons.iter().chain(&self.tabs) {
            b.update_state(&[gtk::accessible::State::Expanded(Some(false))]);
        }
        for b in &self.buttons {
            b.remove_css_class("suggested-action");
        }
        self.clear();
        if let Some(w) = self.previous.upgrade() {
            w.grab_focus();
        }
        self.previous.set(None);
    }

    fn clear(&self) {
        while let Some(w) = self.results.first_child() {
            self.results.remove(&w);
        }
    }

    fn cancel(&self) {
        if let Some(timer) = self.pending.take() {
            timer.remove();
        }
        self.generation.set(self.generation.get().wrapping_add(1));
    }
}

fn clicked(b: &gtk::Button, g: &Gui, action: impl Fn(&Rc<Gui>) + 'static) {
    let weak = g.weak.clone();
    b.connect_clicked(move |_| {
        if let Some(g) = weak.upgrade() {
            action(&g);
        }
    });
}

impl Gui {
    pub(super) fn wire_sidebar(&self) {
        let s = &self.sidebar;
        for (i, &(tab, _, _)) in TABS.iter().enumerate() {
            if let Some(b) = s.buttons.get(i) {
                clicked(b, self, move |g| {
                    if g.sidebar.active.get() == Some(tab) {
                        g.sidebar.dismiss()
                    } else {
                        g.open_sidebar(tab)
                    }
                });
            }
            clicked(&s.tabs[i], self, move |g| g.open_sidebar(tab));
        }
        clicked(&s.close, self, |g| g.sidebar.dismiss());
        clicked(&self.preview.conversation_files, self, |g| {
            g.open_sidebar(Files)
        });
        clicked(&s.today, self, |g| {
            if let Ok(now) = glib::DateTime::now_local() {
                g.sidebar.month.select_day(&now);
            }
        });
        clicked(&s.open, self, |g| match g.sidebar.active.get() {
            Some(Calendar) => g.calendar_window().sidebar_date(g.sidebar.date(), false),
            Some(Contacts) => g.address_book().find_person(&g.sidebar.search.text()),
            _ => {}
        });
        clicked(&s.add, self, |g| match g.sidebar.active.get() {
            Some(Calendar) => g.calendar_window().sidebar_date(g.sidebar.date(), true),
            Some(Contacts) => g.address_book().new_person(),
            _ => {}
        });
        let w = self.weak.clone();
        s.month.connect_day_selected(move |_| {
            if let Some(g) = w.upgrade() {
                g.refresh_sidebar(Calendar);
            }
        });
        let w = self.weak.clone();
        s.calendars.connect_selected_notify(move |_| {
            if let Some(g) = w.upgrade() {
                g.refresh_sidebar(Calendar);
            }
        });
        let w = self.weak.clone();
        s.search.connect_search_changed(move |_| {
            if let Some(g) = w.upgrade()
                && let Some(tab) = g.sidebar.active.get()
                && tab != Files
            {
                g.refresh_sidebar(tab);
            }
        });
        let w = self.weak.clone();
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Bubble);
        keys.connect_key_pressed(move |_, k, _, _| {
            if k == gdk::Key::Escape
                && let Some(g) = w.upgrade()
                && g.sidebar.active.get().is_some()
            {
                g.sidebar.dismiss();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.window.add_controller(keys);
        let w = self.weak.clone();
        s.search.connect_stop_search(move |_| {
            if let Some(g) = w.upgrade() {
                g.sidebar.dismiss();
            }
        });
    }

    fn open_sidebar(&self, tab: Tab) {
        let s = &self.sidebar;
        if s.active.get().is_none() {
            s.previous
                .set(gtk::prelude::GtkWindowExt::focus(&self.window).as_ref());
        }
        s.updating.set(true);
        if s.active.replace(Some(tab)) != Some(tab) {
            s.search.set_text("");
        }
        for (i, &(kind, _, title)) in TABS.iter().enumerate() {
            if kind == tab {
                s.title.set_text(title);
            }
            for b in s.buttons.get(i).into_iter().chain([&s.tabs[i]]) {
                b.update_state(&[gtk::accessible::State::Expanded(Some(kind == tab))]);
                if kind == tab {
                    b.add_css_class("suggested-action");
                } else {
                    b.remove_css_class("suggested-action");
                }
            }
        }
        let calendar = tab == Calendar;
        s.month.set_visible(calendar);
        s.today.set_visible(calendar);
        s.calendars.set_visible(calendar);
        s.add
            .set_label(if calendar { "New Event" } else { "New Contact" });
        s.add.set_visible(tab != Files);
        s.open.set_visible(tab != Files);
        s.search.set_visible(tab != Files);
        s.search.set_placeholder_text(Some(if calendar {
            "Search upcoming events"
        } else {
            "Search all contacts"
        }));
        let em = s
            .panel
            .pango_context()
            .metrics(None, None)
            .approximate_char_width()
            / gtk::pango::SCALE;
        s.panel
            .set_width_request((em * 38).clamp(320, 480).min(self.window.width().max(1)));
        s.panel.set_visible(true);
        s.updating.set(false);
        if tab == Files {
            s.close.grab_focus();
        } else {
            s.search.grab_focus();
        }
        self.refresh_sidebar(tab);
    }

    pub(super) fn refresh_sidebar(&self, tab: Tab) {
        let s = &self.sidebar;
        if s.updating.get() || s.active.get() != Some(tab) {
            return;
        }
        s.cancel();
        s.clear();
        let generation = s.generation.get();
        let weak = self.weak.clone();
        let timer = glib::timeout_add_local_once(Duration::from_millis(100), move || {
            let Some(g) = weak.upgrade() else { return };
            let s = &g.sidebar;
            s.pending.take();
            let (paths, cfg) = (g.paths.clone(), g.cfg());
            let date = s.date();
            let query = s.search.text().trim().to_lowercase();
            let filter = s.filter();
            let rows = if tab == Calendar || !query.is_empty() {
                vec![]
            } else {
                g.list
                    .preview_selection()
                    .map(|row| {
                        let mut rows = g.list.thread_of(row.id);
                        if !rows.iter().any(|r| r.id == row.id) {
                            rows.push(row);
                        }
                        rows
                    })
                    .unwrap_or_default()
            };
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || {
                    let db = Store::open_reader(&paths)?;
                    match tab {
                        Calendar => agenda(&db, &cfg, date, filter, &query),
                        Contacts => people(&db, &cfg, &rows, &query),
                        Files => files(
                            &db,
                            rows,
                            cfg.filters.virus != thurn_core::config::ClamMode::Off,
                        ),
                    }
                })
                .await;
                if let Some(g) = weak.upgrade()
                    && generation == g.sidebar.generation.get()
                {
                    match result {
                        Ok(Ok(data)) => g.show_sidebar_data(data),
                        _ => g
                            .sidebar
                            .results
                            .append(&note("Could not read local data.")),
                    }
                }
            });
        });
        s.pending.replace(Some(timer));
    }
}

#[derive(Default)]
struct Data {
    calendars: Vec<(i64, String)>,
    items: Vec<Entry>,
    empty: &'static str,
}
enum Entry {
    Event(Box<cal::Occurrence>),
    Person(String, String),
    Message(Box<Row>, Vec<String>),
}

fn agenda(
    db: &Store,
    cfg: &Config,
    date: Date,
    filter: Option<i64>,
    query: &str,
) -> anyhow::Result<Data> {
    let mut calendars = cal::visible_calendars(db, cfg)?;
    let mut data = Data {
        calendars: calendars.iter().map(|c| (c.id, c.name.clone())).collect(),
        empty: "No matching events in the next 30 days.",
        ..Default::default()
    };
    if calendars.iter().any(|c| Some(c.id) == filter) {
        calendars.retain(|c| Some(c.id) == filter);
    }
    let from = cal::midnight(Tz::LOCAL, date);
    let until = cal::midnight(Tz::LOCAL, date.checked_add(30.days())?);
    let objects = cal::lookup(db, &calendars, cal::Lookup::Range(from, until))?;
    data.items = cal::agenda(&objects, &calendars, cfg, from, until)
        .into_iter()
        .filter(|e| {
            query.is_empty()
                || e.summary.to_lowercase().contains(query)
                || e.location.to_lowercase().contains(query)
        })
        .map(|e| Entry::Event(Box::new(e)))
        .collect();
    Ok(data)
}

fn people(db: &Store, cfg: &Config, rows: &[Row], query: &str) -> anyhow::Result<Data> {
    let mut data = Data {
        empty: "No matching contacts.",
        ..Default::default()
    };
    if query.is_empty() {
        data.empty = "Select a conversation or search your contacts.";
        let mut seen = std::collections::HashSet::new();
        for row in rows.iter().rev() {
            let mut add = |name: String, email: String| {
                if !email.is_empty() && seen.insert(email.to_lowercase()) {
                    data.items.push(Entry::Person(name, email));
                }
            };
            if let Some(email) = db.sender_addr(row.id)? {
                add(row.sender.clone(), email);
            }
            for a in thurn_core::compose::parse_addrs(&row.recipients) {
                add(a.name.unwrap_or_default(), a.email);
            }
        }
    } else {
        for e in ab::entries(db, &ab::books(db, cfg)?)? {
            let name = e.card.name();
            let emails = e.card.emails();
            let matching = emails
                .iter()
                .find(|(_, a)| a.to_lowercase().contains(query));
            if e.card.matches(query) {
                let email = matching
                    .or_else(|| emails.first())
                    .map(|(_, a)| a.clone())
                    .unwrap_or_default();
                data.items.push(Entry::Person(name, email));
            }
        }
        data.items.sort_by_cached_key(|item| match item {
            Entry::Person(n, _) => n.to_lowercase(),
            _ => String::new(),
        });
    }
    Ok(data)
}

fn files(db: &Store, rows: Vec<Row>, scanning: bool) -> anyhow::Result<Data> {
    let mut data = Data {
        empty: if rows.is_empty() {
            "Select a conversation to see attachments."
        } else {
            "No known attachments in this conversation."
        },
        ..Default::default()
    };
    for row in rows.into_iter().rev().filter(|r| r.attachment) {
        let mut labels = vec![];
        for file in db.attachment_summaries(row.id)? {
            let state = match file.scan {
                Some(Some(_)) => "Threat detected",
                _ if !scanning => "Scanning off",
                Some(None) => "Scanned",
                None => "No scan recorded",
            };
            let location = if file.on_server {
                "On server"
            } else {
                "Downloaded"
            };
            labels.push(format!(
                "{} · {}\n{location} · {state}",
                file.name,
                preview::size_text(file.size)
            ));
        }
        if !labels.is_empty() {
            data.items.push(Entry::Message(Box::new(row), labels));
        }
    }
    Ok(data)
}

impl Gui {
    fn show_sidebar_data(&self, data: Data) {
        let s = &self.sidebar;
        if s.active.get() == Some(Calendar) {
            let selected = s.filter();
            let names = gtk::StringList::new(&["All calendars"]);
            let mut ids = vec![];
            for (id, name) in data.calendars {
                names.append(&name);
                ids.push(id);
            }
            let index = ids
                .iter()
                .position(|&id| Some(id) == selected)
                .map_or(0, |i| i as u32 + 1);
            s.updating.set(true);
            s.ids.replace(ids);
            s.calendars.set_model(Some(&names));
            s.calendars.set_selected(index);
            s.updating.set(false);
        }
        if data.items.is_empty() {
            s.results.append(&note(data.empty));
            return;
        }
        let results = s.results.clone();
        let count = data.items.len();
        let items = Rc::new(RefCell::new(data.items.into_iter()));
        let more = gtk::Button::with_label("Show More");
        let weak = self.weak.clone();
        let target = results.downgrade();
        more.connect_clicked(move |more| {
            let (Some(g), Some(target)) = (weak.upgrade(), target.upgrade()) else {
                return;
            };
            for item in items.borrow_mut().by_ref().take(30) {
                g.sidebar_entry(&target, item);
            }
            more.set_visible(items.borrow().len() > 0);
            if more.parent().is_some() {
                target.reorder_child_after(
                    more,
                    target.last_child().filter(|last| last != more).as_ref(),
                );
            }
        });
        more.emit_clicked();
        if count > 30 {
            results.append(&more);
        }
    }

    fn sidebar_entry(&self, target: &gtk::Box, item: Entry) {
        let b = gtk::Button::builder().css_classes(["flat"]).build();
        let lines = gtk::Box::new(gtk::Orientation::Vertical, 2);
        b.set_child(Some(&lines));
        let title = gtk::Label::builder()
            .xalign(0.)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["heading"])
            .build();
        lines.append(&title);
        match item {
            Entry::Event(event) => {
                title.set_text(&thurn_core::visible_text(&event.summary));
                let format = if event.all_day {
                    "%a %b %d · All day"
                } else if self.cfg().calendar.twelve_hour() {
                    "%a %b %d · %I:%M %p"
                } else {
                    "%a %b %d · %H:%M"
                };
                lines.append(&note(&event.start.strftime(format).to_string()));
                clicked(&b, self, move |g| {
                    g.calendar_window().show_saved_event(&event)
                });
            }
            Entry::Person(name, email) => {
                title.set_text(&thurn_core::visible_text(if name.is_empty() {
                    &email
                } else {
                    &name
                }));
                if !email.is_empty() && email != name && !name.is_empty() {
                    lines.append(&note(&thurn_core::visible_text(&email)));
                }
                clicked(&b, self, move |g| {
                    g.address_book()
                        .find_person(if email.is_empty() { &name } else { &email })
                });
            }
            Entry::Message(row, files) => {
                title.set_text(&thurn_core::visible_text(&row.subject));
                lines.append(&note(&thurn_core::visible_text(&row.sender)));
                for file in files {
                    lines.append(&note(&thurn_core::visible_text(&file)));
                }
                b.set_tooltip_text(Some("Open message to scan, open or save attachments"));
                clicked(&b, self, move |g| {
                    if let Ok(Some(current)) = g.store.row(row.id)
                        && current.message_id == row.message_id
                    {
                        msgwin::MessageWindow::open_files(g, current);
                    } else {
                        g.set_status("Message no longer available", true);
                    }
                });
            }
        }
        target.append(&b);
    }
}

#[test]
#[ignore = "requires isolated GTK"]
fn sidebar_keeps_mail_layout_and_selection() -> anyhow::Result<()> {
    use live::tests::{test_mailboxes, wait};
    let (_app, g, db, first, _) = test_mailboxes()?;
    wait(|| g.rows.load.borrow().is_none() && g.list.total() == 400 && g.search.width() > 0);
    let calendar = db.upsert_calendar(
        thurn_core::config::LOCAL_PIM,
        "local:1",
        "Meetings",
        "",
        false,
        false,
    )?;
    let empty = db.upsert_calendar(
        thurn_core::config::LOCAL_PIM,
        "local:2",
        "Other",
        "",
        false,
        false,
    )?;
    let tomorrow = Tz::LOCAL
        .now()
        .date()
        .tomorrow()?
        .strftime("%Y%m%d")
        .to_string();
    let event = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:one\r\nSUMMARY:Demo meeting\r\nDTSTART;VALUE=DATE:{tomorrow}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    db.transaction(|s| s.put_event(calendar, "one", "v1", &event))?;
    store::local_pim::create_book(&g.paths, "People")?;
    let book = ab::books(&db, &g.cfg())?.remove(0);
    store::local_pim::import_cards(
        &g.paths,
        &book,
        vec![thurn_dav::vcard::Card::new("one", "Georgia")],
    )?;
    let raw = b"From: Steve <steve@example.org>\r\nTo: Bob <bob@example.org>\r\nSubject: Example\r\nContent-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\nHi\r\n--x\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=report.pdf\r\n\r\nPDF\r\n--x--\r\n";
    db.insert_headers(
        first,
        &[store::parse_header(
            201,
            raw,
            Some(201),
            raw.len() as u32,
            0,
        )],
    )?;
    db.store_body(first, 201, raw)?;
    let id = db.max_message_id()?;
    g.reload_rows();
    wait(|| g.list.total() == 401);
    gio::prelude::ActionGroupExt::activate_action(
        &g.window,
        "reading-pane",
        Some(&"hidden".to_variant()),
    );
    g.list.go_to(id);
    wait(|| g.list.preview_selection().is_some_and(|r| r.id == id) && !g.preview.root.is_mapped());
    let width = g.list.view.width();
    let split = g.folders_paned.position();
    let s = &g.sidebar;
    assert!(!s.panel.get_visible());
    s.buttons[0].emit_clicked();
    wait(|| s.panel.is_mapped() && s.results.first_child().is_some());
    assert_eq!(s.title.text(), "Calendar");
    assert!(s.results.first_child().unwrap().is::<gtk::Button>());
    let second = s.ids.borrow().iter().position(|id| *id == empty).unwrap();
    s.calendars.set_selected(second as u32 + 1);
    wait(|| {
        s.results
            .first_child()
            .and_downcast::<gtk::Label>()
            .is_some_and(|l| l.text().starts_with("No matching events"))
    });
    s.calendars.set_selected(0);
    wait(|| {
        s.results
            .first_child()
            .is_some_and(|w| w.is::<gtk::Button>())
    });
    assert_eq!(g.list.view.width(), width);
    s.buttons[1].emit_clicked();
    wait(|| {
        s.results
            .first_child()
            .is_some_and(|b| b.is::<gtk::Button>())
    });
    assert_eq!(s.title.text(), "Contacts");
    assert!(s.results.first_child().unwrap().next_sibling().is_some());
    g.list.selection.unselect_all();
    s.search.set_text("Georgia");
    wait(|| {
        s.results
            .first_child()
            .and_downcast::<gtk::Button>()
            .and_then(|b| b.child())
            .and_then(|b| b.first_child())
            .and_downcast::<gtk::Label>()
            .is_some_and(|l| l.text() == "Georgia")
    });
    g.list.go_to(id);
    wait(|| g.list.preview_selection().is_some_and(|r| r.id == id));
    s.tabs[2].emit_clicked();
    wait(|| {
        s.results
            .first_child()
            .is_some_and(|b| b.is::<gtk::Button>())
    });
    let button = s
        .results
        .first_child()
        .and_downcast::<gtk::Button>()
        .unwrap();
    let label = button
        .child()
        .unwrap()
        .last_child()
        .and_downcast::<gtk::Label>()
        .unwrap();
    assert!(label.text().contains("report.pdf") && label.text().contains("Downloaded"));
    assert_eq!(g.folders_paned.position(), split);
    assert_eq!(g.list.view.width(), width);
    assert_eq!(g.list.selected().unwrap().id, id);
    assert!(g.shown.get().is_none() && g.shown_at.get().is_none());
    button.emit_clicked();
    wait(|| {
        g.windows
            .messages
            .borrow()
            .iter()
            .filter_map(std::rc::Weak::upgrade)
            .any(|w| w.id() == id && w.window.is_visible())
    });
    let window = g
        .windows
        .messages
        .borrow()
        .last()
        .unwrap()
        .upgrade()
        .unwrap();
    let expanded = || {
        crate::local_pim_test::find(window.window.upcast_ref(), &|e: &gtk::Expander| {
            e.is_expanded()
        })
        .is_some()
    };
    wait(expanded);
    window.window.close();
    s.close.emit_clicked();
    s.buttons[1].emit_clicked();
    s.buttons[1].emit_clicked();
    assert!(!s.panel.get_visible());
    g.window.close();
    Ok(())
}
