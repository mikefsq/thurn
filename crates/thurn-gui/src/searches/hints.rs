//! Complete a single search term. The entry remains the source of truth for
//! filtering, saved searches and folder changes.
use crate::Gui;
use gtk::{gdk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    ops::Range,
    rc::{Rc, Weak},
};

const WIDTH: i32 = 360;

const FIELDS: &[(&str, &str)] = &[
    ("From", "from:"),
    ("To", "to:"),
    ("Subject", "subject:"),
    ("Body", "body:"),
    ("Date…", "on:"),
    ("Has attachment", "has:attachment"),
    ("Attachment name", "filename:"),
    ("Unread", "is:unread"),
    ("VIP senders", "is:vip"),
    ("Flagged", "is:flagged"),
    ("Flag color", "flag:"),
    ("More status filters", "is:"),
    ("Tag", "tag:"),
    ("Folder", "in:"),
    ("Account", "account:"),
    ("On or after…", "after:"),
    ("Before…", "before:"),
    ("Exact sender address", "from-address:"),
    ("Larger than", "larger:"),
    ("Smaller than", "smaller:"),
];

const DATES: &[(&str, &str)] = &[
    ("Last 24 hours", "newer:1d"),
    ("Last 7 days", "newer:7d"),
    ("Last 30 days", "newer:30d"),
    ("Older than a year", "older:1y"),
];

struct Hint {
    label: String,
    term: String,
}

fn current(q: &str, position: i32) -> Range<usize> {
    // GTK counts characters, the query parser uses UTF-8 byte offsets.
    let at = q
        .char_indices()
        .nth(position as usize)
        .map_or(q.len(), |(i, _)| i);
    thurn_core::search::term_ranges(q)
        .find(|r| r.start <= at && at <= r.end)
        .unwrap_or(at..at)
}

fn insert(q: &str, range: Range<usize>, term: &str) -> (String, i32) {
    let mut out = q[..range.start].to_owned();
    out.push_str(term);
    let rest = &q[range.end..];
    if !term.ends_with(':') && rest.is_empty() {
        out.push(' ');
    }
    let caret = out.chars().count() as i32;
    out.push_str(rest);
    (out, caret)
}

fn literal(value: &str) -> String {
    if value.contains(char::is_whitespace) {
        format!("\"{value}\"")
    } else {
        value.to_owned()
    }
}

fn fields(token: &str) -> Vec<Hint> {
    let lower = token.to_lowercase();
    let mut rows = Vec::new();
    for &(label, term) in FIELDS.iter().chain(DATES) {
        if term.starts_with(&lower) || label.to_lowercase().starts_with(&lower) {
            rows.push(Hint {
                label: label.into(),
                term: term.into(),
            });
        }
    }
    // A word already typed can also become a field value.
    if !token.is_empty() && !token.contains(':') {
        let value = literal(token.trim_matches('"'));
        if !value.is_empty() {
            for &(label, prefix) in &FIELDS[..4] {
                rows.push(Hint {
                    label: label.into(),
                    term: format!("{prefix}{value}"),
                });
            }
        }
    }
    rows
}

fn hints(g: &Gui, token: &str) -> Vec<Hint> {
    let Some((key, value)) = token.split_once(':') else {
        return fields(token);
    };
    let key = key.to_ascii_lowercase();
    let value = value.trim_matches('"').to_lowercase();
    let mut rows = Vec::new();
    let mut add = |label: &str, v: &str| {
        if !v.contains('"')
            && (v.to_lowercase().contains(&value) || label.to_lowercase().contains(&value))
        {
            rows.push(Hint {
                label: label.to_owned(),
                term: format!("{key}:{}", literal(v)),
            });
        }
    };
    match key.as_str() {
        "is" => {
            for v in [
                "unread",
                "read",
                "vip",
                "flagged",
                "answered",
                "draft",
                "suspicious",
                "dangerous",
                "new-sender",
                "spam",
                "virus",
            ] {
                add(&v.replace('-', " "), v);
            }
        }
        "flag" => {
            for color in thurn_core::store::FlagColor::ALL {
                add(color.name(), color.name());
            }
        }
        "has" => add("Has attachment", "attachment"),
        "in" => {
            let folders = g.folder_state.list.borrow();
            let mut names: Vec<_> = folders
                .iter()
                .filter(|f| f.selectable)
                .map(|f| &f.name)
                .collect();
            names.sort_unstable();
            names.dedup();
            for name in names {
                add(name, name);
            }
        }
        "account" => {
            let cfg = g.cfg();
            for name in cfg.mailbox_names() {
                let label = cfg.account_label(name);
                add(
                    label,
                    if cfg.account_key(label).ok() == Some(name) && !label.contains('"') {
                        label
                    } else {
                        name
                    },
                );
            }
        }
        "tag" => {
            for tag in g.cfg().tags() {
                add(&tag.name, &tag.name);
            }
        }
        "on" | "after" | "before" => rows.push(Hint {
            label: "Choose date…".into(),
            term: format!("{key}:"),
        }),
        "older" | "newer" => {
            for (label, v) in [
                ("24 hours", "1d"),
                ("7 days", "7d"),
                ("30 days", "30d"),
                ("1 year", "1y"),
            ] {
                add(label, v);
            }
        }
        "larger" | "smaller" => {
            for v in ["100K", "1M", "5M", "10M", "25M"] {
                add(v, v);
            }
        }
        _ => {}
    }
    rows.retain(|h| !h.term.eq_ignore_ascii_case(token) || h.term.ends_with(':'));
    rows
}

struct Helpers {
    generation: Cell<u64>,
    gui: Weak<Gui>,
    pop: gtk::Popover,
    list: gtk::ListBox,
    scroll: gtk::ScrolledWindow,
    choices: RefCell<Vec<Hint>>,
    range: RefCell<Range<usize>>,
    calendar: Cell<bool>,
    editing: Cell<bool>,
    pending: RefCell<Option<glib::SourceId>>,
}

impl Gui {
    pub(crate) fn install_search_hints(self: &Rc<Self>) {
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .activate_on_single_click(true)
            .can_focus(false)
            .css_classes(["navigation-sidebar"])
            .build();
        let scroll = gtk::ScrolledWindow::builder()
            .child(&list)
            .hscrollbar_policy(gtk::PolicyType::Never)
            // Reserve the theme's scrollbar width beside the search terms.
            .overlay_scrolling(false)
            .width_request(WIDTH)
            .propagate_natural_height(true)
            .max_content_height(310)
            .build();
        let pop = gtk::Popover::builder()
            .child(&scroll)
            .autohide(false)
            .has_arrow(false)
            .halign(gtk::Align::Start)
            .build();
        pop.set_parent(&self.search);
        let h = Rc::new(Helpers {
            generation: Cell::new(0),
            gui: Rc::downgrade(self),
            pop,
            list,
            scroll,
            choices: Default::default(),
            range: Default::default(),
            calendar: Cell::new(false),
            editing: Cell::new(false),
            pending: Default::default(),
        });
        let w = Rc::downgrade(&h);
        h.pop.connect_closed(move |_| {
            if let Some(h) = w.upgrade() {
                h.calendar.set(false);
            }
        });
        let w = Rc::downgrade(&h);
        h.list.connect_row_activated(move |_, row| {
            if let Some(h) = w.upgrade() {
                h.accept(row.index());
            }
        });
        let focus = gtk::EventControllerFocus::new();
        let hints = h.clone();
        focus.connect_enter(move |_| hints.schedule());
        let hints = h.clone();
        focus.connect_leave(move |_| hints.close());
        self.search.add_controller(focus);
        let hints = h.clone();
        self.search.connect_changed(move |entry| {
            if entry.text().is_empty() {
                hints.close();
            } else {
                hints.schedule();
            }
        });
        let hints = h.clone();
        self.search.connect_cursor_position_notify(move |_| {
            if hints.pop.get_visible() && !hints.calendar.get() {
                hints.schedule();
            }
        });
        let press = gtk::GestureClick::new();
        press.set_propagation_phase(gtk::PropagationPhase::Capture);
        let hints = h.clone();
        press.connect_pressed(move |_, _, _, _| {
            if !hints.calendar.get() {
                hints.schedule();
            }
        });
        self.search.add_controller(press);
        // Clicking a non-focusable part of the window won't trigger focus leave.
        let outside = gtk::GestureClick::new();
        outside.set_button(0);
        outside.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&h);
        outside.connect_pressed(move |_, _, x, y| {
            if let Some(h) = weak.upgrade()
                && h.pop.get_visible()
                && let Some(g) = h.gui.upgrade()
                && !g
                    .window
                    .pick(x, y, gtk::PickFlags::DEFAULT)
                    .is_some_and(|w| {
                        w == *g.search.upcast_ref::<gtk::Widget>() || w.is_ancestor(&g.search)
                    })
            {
                h.close();
            }
        });
        self.window.add_controller(outside);
        let keys = gtk::EventControllerKey::new();
        keys.set_name(Some("search-suggestions"));
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let hints = h.clone();
        keys.connect_key_pressed(move |_, key, _, mods| {
            if mods.is_empty() && hints.key(key) {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        self.search.add_controller(keys);
        self.search.connect_destroy(move |_| {
            h.close();
            if h.pop.parent().is_some() {
                h.pop.unparent();
            }
        });
    }
}

impl Helpers {
    fn close(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        if let Some(id) = self.pending.take() {
            id.remove();
        }
        self.pop.popdown();
        self.calendar.set(false);
    }

    fn schedule(self: &Rc<Self>) {
        if self.editing.get() || self.pending.borrow().is_some() {
            return;
        }
        // Wait until GTK has updated the cursor and selection for this edit.
        let weak = Rc::downgrade(self);
        let id = glib::idle_add_local_once(move || {
            if let Some(h) = weak.upgrade() {
                h.pending.take();
                h.show();
            }
        });
        self.pending.replace(Some(id));
    }

    fn show(self: &Rc<Self>) {
        let Some(g) = self.gui.upgrade() else { return };
        let entry = &g.search;
        if !entry.is_mapped()
            || !gtk::prelude::GtkWindowExt::focus(&g.window)
                .is_some_and(|w| w.is_ancestor(entry) || w == *entry.upcast_ref::<gtk::Widget>())
        {
            return;
        }
        let q = entry.text();
        let range = current(&q, entry.position());
        self.generation.set(self.generation.get().wrapping_add(1));
        let generation = self.generation.get();
        let token = &q[range.clone()];
        if let Some((key, value)) = token.split_once(':')
            && matches!(key.to_ascii_lowercase().as_str(), "from" | "from-address" | "to") {
            self.pop.popdown();
            self.choices.borrow_mut().clear();
            let (key, value) = (key.to_ascii_lowercase(), value.trim_matches('"').to_owned());
            let (weak, book, text, position) = (Rc::downgrade(self), g.contacts.clone(), q.to_string(), entry.position());
            glib::spawn_future_local(async move {
                let result = gtk::gio::spawn_blocking(move || book.query(&value, 8)).await;
                let Some(me) = weak.upgrade() else { return };
                let Some(g) = me.gui.upgrade() else { return };
                if me.generation.get() != generation || g.search.text() != text || g.search.position() != position { return; }
                let contacts = match result {
                    Ok(Ok(c)) => c,
                    Ok(Err(e)) => { log::warn!("search completion: {e:#}"); vec![] },
                    Err(_) => vec![],
                };
                let options = contacts.into_iter().filter(|c| !c.email.is_empty() && !c.email.contains('"')).map(|c| Hint {
                    label: c.name.unwrap_or_else(|| c.email.clone()),
                    term: format!("{key}:{}", literal(&c.email)),
                }).filter(|h| !h.term.eq_ignore_ascii_case(&text[range.clone()])).collect();
                me.present(options, range);
            });
            return;
        }
        self.present(hints(&g, token), range);
    }

    fn present(&self, options: Vec<Hint>, range: Range<usize>) {
        self.range.replace(range);
        self.calendar.set(false);
        if options.is_empty() {
            self.close();
            return;
        }
        self.pop.set_can_focus(false);
        self.pop.set_child(Some(&self.scroll));
        self.list.remove_all();
        for hint in options.iter().take(60) {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            row.set_margin_start(8);
            row.set_margin_end(8);
            row.set_tooltip_text(Some(&thurn_core::visible_text(&hint.term)));
            for (text, right) in [(&hint.label, false), (&hint.term, true)] {
                let label = gtk::Label::builder()
                    .label(thurn_core::visible_text(text).as_ref())
                    .xalign(if right { 1. } else { 0. })
                    .hexpand(!right)
                    .max_width_chars(22)
                    .ellipsize(gtk::pango::EllipsizeMode::End)
                    .build();
                if right {
                    label.add_css_class("dim");
                }
                row.append(&label);
            }
            self.list.append(&row);
        }
        self.choices.replace(options);
        self.scroll.vadjustment().set_value(0.);
        self.pop.popup();
        self.pop.present();
    }

    fn key(self: &Rc<Self>, key: gdk::Key) -> bool {
        if key == gdk::Key::Escape {
            if self.calendar.get() {
                if let Some(g) = self.gui.upgrade() {
                    g.search.grab_focus();
                }
                self.show();
            } else if self.pop.get_visible() {
                self.close();
            } else if let Some(g) = self.gui.upgrade()
                && !g.search.text().is_empty()
            {
                g.search.set_text("");
                self.close();
            } else {
                return false;
            }
            return true;
        }
        if self.calendar.get() {
            return false;
        }
        if key == gdk::Key::Down && (!self.pop.get_visible() || self.pending.borrow().is_some()) {
            self.close();
            self.show();
        }
        if !self.pop.get_visible() {
            return false;
        }
        let picked = self.list.selected_row().map(|r| r.index());
        match key {
            gdk::Key::Down | gdk::Key::Up => {
                let delta = if key == gdk::Key::Down { 1 } else { -1 };
                let index = picked.map_or(0, |i| (i + delta).max(0));
                if let Some(row) = self.list.row_at_index(index) {
                    self.list.select_row(Some(&row));
                    let Some(bounds) = row.compute_bounds(&self.list) else {
                        return true;
                    };
                    let top = bounds.y() as f64;
                    self.scroll
                        .vadjustment()
                        .clamp_page(top, top + row.height() as f64);
                }
            }
            gdk::Key::Tab | gdk::Key::Return | gdk::Key::KP_Enter => {
                let Some(i) = picked else {
                    self.close();
                    return false;
                };
                self.accept(i);
            }
            _ => return false,
        }
        true
    }

    fn accept(self: &Rc<Self>, index: i32) {
        let Some(term) = self
            .choices
            .borrow()
            .get(index as usize)
            .map(|h| h.term.clone())
        else {
            return;
        };
        if matches!(term.as_str(), "on:" | "after:" | "before:") {
            self.pick_date(&term);
        } else {
            self.apply(&term);
        }
    }

    fn apply(self: &Rc<Self>, term: &str) {
        let Some(g) = self.gui.upgrade() else { return };
        let entry = &g.search;
        let range = self.range.borrow().clone();
        let q = entry.text();
        if q.get(range.clone()).is_none() {
            self.close();
            return;
        }
        let (text, caret) = insert(&q, range, term);
        self.editing.set(true);
        self.close();
        entry.grab_focus();
        entry.set_text(&text);
        entry.set_position(caret);
        self.editing.set(false);
        if term.ends_with(':') {
            self.show();
        }
    }

    fn pick_date(self: &Rc<Self>, term: &str) {
        self.calendar.set(true);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 6);
        body.set_width_request(WIDTH);
        let cal = gtk::Calendar::new();
        if let Some(g) = self.gui.upgrade()
            && let Some(token) = g.search.text().get(self.range.borrow().clone())
            && let Some((_, value)) = token.split_once(':')
            && let Ok(day) = value.trim_matches('"').parse::<jiff::civil::Date>()
            && let Ok(d) = glib::DateTime::from_local(
                day.year().into(),
                day.month().into(),
                day.day().into(),
                12,
                0,
                0.,
            )
        {
            cal.select_day(&d);
        }
        let op = gtk::DropDown::from_strings(&["On", "On or after", "Before"]);
        op.set_selected(match term {
            "after:" => 1,
            "before:" => 2,
            _ => 0,
        });
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        op.set_hexpand(true);
        let apply = gtk::Button::with_label("Use Date");
        apply.add_css_class("suggested-action");
        top.append(&op);
        top.append(&apply);
        body.append(&top);
        body.append(&cal);
        let weak = Rc::downgrade(self);
        apply.connect_clicked(move |_| {
            let Some(h) = weak.upgrade() else { return };
            let key = match op.selected() {
                1 => "after",
                2 => "before",
                _ => "on",
            };
            let d = cal.date();
            h.apply(&format!(
                "{key}:{:04}-{:02}-{:02}",
                d.year(),
                d.month(),
                d.day_of_month()
            ));
        });
        let shortcuts = gtk::Box::new(gtk::Orientation::Horizontal, 3);
        for &(name, value) in &DATES[..3] {
            let b = gtk::Button::with_label(name);
            b.add_css_class("flat");
            let weak = Rc::downgrade(self);
            b.connect_clicked(move |_| {
                if let Some(h) = weak.upgrade() {
                    h.apply(value);
                }
            });
            shortcuts.append(&b);
        }
        body.append(&shortcuts);
        self.pop.set_can_focus(true);
        self.pop.set_child(Some(&body));
        self.pop.popup();
        self.pop.present();
        apply.grab_focus();
    }
}

#[test]
fn edits_only_the_term_under_the_caret() {
    let q = r#"from:José subject:"team budget" is:unread"#;
    let range = current(q, 25);
    assert_eq!(&q[range.clone()], r#"subject:"team budget""#);
    let (text, pos) = insert(q, range, "subject:旅行");
    assert_eq!(text, "from:José subject:旅行 is:unread");
    assert_eq!(pos as usize, "from:José subject:旅行".chars().count());
    assert_eq!(
        insert("a ", current("a ", 2), "is:read"),
        ("a is:read ".into(), 10)
    );
    assert!(
        fields("\"team budget\"")
            .iter()
            .any(|h| h.term == r#"subject:"team budget""#)
    );
    for h in fields("") {
        thurn_core::search::parse(&h.term).unwrap();
    }
}

#[test]
#[ignore = "requires isolated GTK"]
fn search_helpers_keep_scope_and_query() -> anyhow::Result<()> {
    use crate::{
        live::tests::{test_mailboxes, wait},
        local_pim_test::find,
    };
    let (_app, g, _db, first, second) = test_mailboxes()?;
    wait(|| g.rows.load.borrow().is_none() && g.list.total() == 400 && g.search.is_mapped());
    g.window.set_focusable(true);
    g.window.present();
    let entry = &g.search;
    entry.grab_focus();
    let keys = entry
        .observe_controllers()
        .iter::<glib::Object>()
        .flatten()
        .filter_map(|c| c.downcast::<gtk::EventController>().ok())
        .find(|k| k.name().as_deref() == Some("search-suggestions"))
        .unwrap()
        .downcast::<gtk::EventControllerKey>()
        .unwrap();
    let key = |k: gdk::Key| {
        assert!(keys.emit_by_name::<bool>("key-pressed", &[&k, &0u32, &gdk::ModifierType::empty()]))
    };
    let option = |s: &str| {
        find(entry.upcast_ref(), &|l: &gtk::Label| {
            l.text() == s && l.is_mapped()
        })
        .is_some()
    };
    wait(|| option("from:"));
    let list = find(entry.upcast_ref(), &|l: &gtk::ListBox| l.is_mapped()).unwrap();
    wait(|| list.width() > 280);
    let scroll = find(entry.upcast_ref(), &|w: &gtk::ScrolledWindow| w.is_mapped()).unwrap();
    let bar = scroll.vscrollbar();
    wait(|| bar.is_mapped() && bar.width() > 0);
    let row = list.row_at_index(0).unwrap().child().unwrap();
    let text = row.compute_bounds(&scroll).unwrap();
    let gutter = bar.compute_bounds(&scroll).unwrap();
    assert!(text.x() >= 8.0 && text.x() + text.width() + 8.0 <= gutter.x());
    assert!(
        hints(&g, "account:sec")
            .iter()
            .any(|h| h.term == "account:second")
    );
    assert_eq!(hints(&g, "in:in").len(), 1);
    for prefix in [
        "has:", "is:", "larger:", "newer:", "tag:", "account:", "in:",
    ] {
        for h in hints(&g, prefix) {
            thurn_core::search::parse(&g.cfg().resolve_search(&h.term))?;
        }
    }
    let type_query = |s: &str| {
        entry.set_text(s);
        entry.set_position(-1);
    };
    type_query("sub");
    wait(|| option("subject:sub"));
    key(gdk::Key::Down);
    key(gdk::Key::Tab);
    assert_eq!(entry.text(), "subject:");
    type_query("subject:Test on:2025-04-11");
    wait(|| option("Choose date…"));
    key(gdk::Key::Down);
    key(gdk::Key::Return);
    let button = || {
        find(entry.upcast_ref(), &|b: &gtk::Button| {
            b.label().as_deref() == Some("Use Date") && b.is_mapped()
        })
    };
    wait(|| button().is_some());
    let calendar = find(entry.upcast_ref(), &|_: &gtk::Calendar| true).unwrap();
    let initial = calendar.date();
    assert_eq!(
        (initial.year(), initial.month(), initial.day_of_month()),
        (2025, 4, 11)
    );
    calendar.select_day(&glib::DateTime::from_local(2026, 5, 14, 12, 0, 0.)?);
    button().unwrap().emit_clicked();
    assert_eq!(entry.text(), "subject:Test on:2026-05-14 ");
    type_query("subject:Test is:un");
    wait(|| option("is:unread"));
    key(gdk::Key::Escape);
    assert_eq!(entry.text(), "subject:Test is:un");
    key(gdk::Key::Escape);
    assert!(entry.text().is_empty());
    type_query("subject:Test");
    for folder in [first, second] {
        assert!(g.folders.select_folder(folder));
        wait(|| {
            g.rows.load.borrow().is_none()
                && g.list.total() == 200
                && g.rows.context.borrow().as_ref()
                    == Some(&(crate::View::Folder(folder), "subject:Test".to_string()))
        });
        assert_eq!(g.query(), "subject:Test");
    }
    Ok(())
}
