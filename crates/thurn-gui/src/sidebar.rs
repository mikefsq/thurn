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
    Tasks,
    Files,
}
use Tab::*;

const TABS: [(Tab, &str, &str); 4] = [
    (Calendar, "x-office-calendar-symbolic", "Calendar"),
    (Contacts, "x-office-address-book-symbolic", "Contacts"),
    (Tasks, "checkbox-checked-symbolic", "Tasks"),
    (Files, "mail-attachment-symbolic", "Attachments"),
];

// The theme's suggested-action button can change its border and padding.
// Reserve the outline both when selected and when idle.
pub(super) const CSS: &str = r#"
button.sidebar-switch {
    min-width: 18px;
    min-height: 18px;
    padding: 6px 8px;
    border: 1px solid transparent;
}
button.sidebar-switch.sidebar-active {
    background-color: alpha(@theme_selected_bg_color, 0.14);
    border-color: @theme_selected_bg_color;
}
button.sidebar-switch.sidebar-tasks image { color: #9366db; }
button.sidebar-card { min-width: 16px; min-height: 16px; padding: 4px; }
"#;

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
        top.set_margin_top(4);
        top.set_margin_end(4);
        let title = gtk::Label::builder()
            .xalign(0.)
            .hexpand(true)
            .margin_start(10)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["heading"])
            .build();
        top.append(&title);
        let mut buttons = vec![];
        let mut tabs = vec![];
        for (tab, name, label) in TABS {
            let switch = || {
                let b = icon(name, label);
                b.add_css_class("sidebar-switch");
                if tab == Tasks {
                    b.add_css_class("sidebar-tasks");
                }
                b
            };
            if tab != Files {
                let b = switch();
                toolbar.append(&b);
                buttons.push(b);
            }
            let b = switch();
            top.append(&b);
            tabs.push(b);
        }
        let close = icon("window-close-symbolic", "Close sidebar (Esc)");
        close.add_css_class("sidebar-switch");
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
            b.remove_css_class("sidebar-active");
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
            Some(Tasks) => g
                .tasks_window()
                .open_sidebar_search(&g.sidebar.search.text()),
            _ => {}
        });
        clicked(&s.add, self, |g| match g.sidebar.active.get() {
            Some(Calendar) => g.calendar_window().sidebar_date(g.sidebar.date(), true),
            Some(Contacts) => g.address_book().new_person(),
            Some(Tasks) => g.tasks_window().capture(false, None, None),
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
                    b.add_css_class("sidebar-active");
                } else {
                    b.remove_css_class("sidebar-active");
                }
            }
        }
        let calendar = tab == Calendar;
        s.month.set_visible(calendar);
        s.today.set_visible(calendar);
        s.calendars.set_visible(calendar);
        s.add.set_label(match tab {
            Calendar => "New Event",
            Tasks => "New Task",
            Contacts | Files => "New Contact",
        });
        s.add.set_visible(tab != Files);
        s.open.set_visible(tab != Files);
        s.search.set_visible(tab != Files);
        s.search.set_placeholder_text(Some(match tab {
            Calendar => "Search upcoming events",
            Tasks => "Search open tasks",
            Contacts | Files => "Search all contacts",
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
            let rows = if matches!(tab, Calendar | Tasks) || !query.is_empty() {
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
                        Tasks => Ok(Data {
                            items: crate::tasks::sidebar_tasks(&db, &cfg, &query)?
                                .into_iter()
                                .map(Entry::Task)
                                .collect(),
                            empty: if query.is_empty() {
                                "No open tasks."
                            } else {
                                "No matching open tasks."
                            },
                            ..Default::default()
                        }),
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
    Person(String, String, Option<i64>),
    Task(crate::tasks::SidebarTask),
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
                    data.items.push(Entry::Person(name, email, None));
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
                data.items.push(Entry::Person(name, email, Some(e.id)));
            }
        }
        data.items.sort_by_cached_key(|item| match item {
            Entry::Person(n, _, _) => n.to_lowercase(),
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
            Entry::Task(task) => {
                title.set_text(&thurn_core::visible_text(&task.title));
                lines.append(&note(&thurn_core::visible_text(&task.detail)));
                clicked(&b, self, move |g| g.tasks_window().reveal(&task.id));
            }
            Entry::Person(name, email, card) => {
                title.set_text(&thurn_core::visible_text(if name.is_empty() {
                    &email
                } else {
                    &name
                }));
                if !email.is_empty() && email != name && !name.is_empty() {
                    lines.append(&note(&thurn_core::visible_text(&email)));
                }
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
                b.set_hexpand(true);
                let address = thurn_core::compose::parse_addrs(&email);
                if let [addr] = address.as_slice()
                    && addr.email.eq_ignore_ascii_case(email.trim())
                {
                    let mut to = addr.clone();
                    if !name.is_empty() && !name.eq_ignore_ascii_case(&email) {
                        to.name = Some(thurn_core::terminal_text(&name, false).into_owned());
                    }
                    b.set_tooltip_text(Some(&format!(
                        "Write to {}",
                        thurn_core::visible_text(&email)
                    )));
                    clicked(&b, self, move |g| g.compose_to(vec![to.clone()]));
                } else {
                    b.set_sensitive(false);
                    lines.append(&note("No email address"));
                }
                let open = icon("window-new-symbolic", "Open contact card");
                open.add_css_class("sidebar-card");
                open.set_valign(gtk::Align::Center);
                open.set_margin_end(6);
                open.update_property(&[gtk::accessible::Property::Label(&format!(
                    "Open contact card for {}",
                    title.text()
                ))]);
                clicked(&open, self, move |g| {
                    let account = g.list.selected().and_then(|r| g.account_of(r.folder_id));
                    g.address_book()
                        .open_sidebar_contact(card, &name, &email, account);
                });
                row.append(&b);
                row.append(&open);
                target.append(&row);
                return;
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
        vec![thurn_ical::vcard::Card::new("one", "Georgia")],
    )?;
    let acct = g.cfg().pim_account(thurn_core::config::LOCAL_PIM)?;
    thurn_core::send::block_on(cal::create_collection(
        &acct,
        &g.paths,
        cal::CollectionKind::Tasks,
        None,
        "Work",
        "",
    ))?;
    let list = cal::calendars(&db)?
        .into_iter()
        .find(|c| c.has_tasks())
        .unwrap()
        .task_list_id();
    cal::save_tasks(
        &g.paths,
        &g.cfg(),
        &[cal::TaskAction::Create(
            list,
            cal::TaskEdit {
                title: Some("Review quote".into()),
                ..Default::default()
            },
            cal::Workflow::default(),
        )],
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
    let positions = |buttons: &[gtk::Button]| {
        buttons
            .iter()
            .map(|b| {
                let rect = b.child().unwrap().compute_bounds(&g.window).unwrap();
                (rect.x(), rect.y(), rect.width(), rect.height())
            })
            .collect::<Vec<_>>()
    };
    let original = positions(&s.buttons);
    s.buttons[0].emit_clicked();
    wait(|| s.panel.is_mapped() && s.results.first_child().is_some());
    assert_eq!(positions(&s.buttons), original);
    let top = positions(&s.tabs);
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
    wait(|| s.results.first_child().is_some_and(|b| b.is::<gtk::Box>()));
    assert_eq!(positions(&s.buttons), original);
    assert_eq!(positions(&s.tabs), top);
    assert_eq!(s.title.text(), "Contacts");
    let person = s.results.first_child().unwrap();
    assert!(person.next_sibling().is_some());
    let write = person.first_child().and_downcast::<gtk::Button>().unwrap();
    write.emit_clicked();
    wait(|| !g.send_queue.composers.borrow().is_empty());
    let compose = g.send_queue.composers.borrow()[0].clone();
    assert!(
        crate::local_pim_test::find(compose.window().upcast_ref(), &|e: &gtk::Entry| e
            .text()
            .contains("steve@example.org"))
        .is_some()
    );
    assert!(g.windows.address_book.borrow().is_none());
    compose.close();
    g.list.selection.unselect_all();
    s.search.set_text("Georgia");
    wait(|| {
        crate::local_pim_test::find(s.results.upcast_ref(), &|l: &gtk::Label| {
            l.text() == "Georgia"
        })
        .is_some()
    });
    let person = s.results.first_child().unwrap();
    assert!(!person.first_child().unwrap().is_sensitive());
    let open = person.last_child().and_downcast::<gtk::Button>().unwrap();
    open.emit_clicked();
    let book = g.windows.address_book.borrow().clone().unwrap();
    wait(|| {
        crate::local_pim_test::find(book.window.upcast_ref(), &|l: &gtk::Label| {
            l.text().starts_with("Georgia\n")
        })
        .is_some()
    });
    book.window.close();
    g.list.go_to(id);
    wait(|| g.list.preview_selection().is_some_and(|r| r.id == id));
    s.buttons[2].emit_clicked();
    wait(|| {
        s.results
            .first_child()
            .is_some_and(|b| b.is::<gtk::Button>())
    });
    assert_eq!(positions(&s.buttons), original);
    assert_eq!(positions(&s.tabs), top);
    assert_eq!(s.title.text(), "Tasks");
    assert!(
        crate::local_pim_test::find(s.results.upcast_ref(), &|l: &gtk::Label| l.text()
            == "Review quote")
        .is_some()
    );
    assert!(g.windows.tasks.borrow().is_none());
    s.results
        .first_child()
        .and_downcast::<gtk::Button>()
        .unwrap()
        .emit_clicked();
    let tasks = gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Window>().ok())
        .find(|w| w.title().as_deref() == Some("Tasks — Thurn"))
        .unwrap();
    wait(|| tasks.is_mapped());
    tasks.close();
    s.tabs[3].emit_clicked();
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
