//! Column order, widths, visibility and sorting.
use super::{area, bridge, load, state, view};
use crate::Gui;
use area::{Column, Place, Places};
use slint::{ModelRc, SharedString, VecModel};
use std::{cell::{Cell, RefCell}, rc::Rc};
use thurn_app::{mailbox::{View, list::sort_key}, ui_state::{OPTIONAL_COLUMNS, UiState}};

/// Key, header, menu label and default width, in default order.
const COLUMNS: [(&str, &str, &str, i32); 13] = [
    ("account-color", "", "Account Color", 18),
    ("flag", "", "Flags", 34),
    ("status", "", "Status", 38),
    ("subject", "Subject", "Subject", 420),
    ("from", "Correspondents", "Correspondents", 240),
    ("to", "Recipients", "Recipients", 200),
    ("date", "Date", "Date", 130),
    ("size", "Size", "Size", 70),
    ("tags", "Tags", "Tags", 120),
    ("account", "Account", "Account", 110),
    ("mailbox", "Mailbox", "Mailbox", 140),
    ("attach", "", "Attachments", 34),
    ("priority", "!!", "Priority", 34),
];
const NARROW: [&str; 5] = ["account-color", "flag", "status", "attach", "priority"];
const MIN_WIDTH: i32 = 32;
const MIN_TEXT: i32 = 64;
const COUNT: usize = COLUMNS.len();
const SUBJECT: usize = 3;
const FROM: usize = 4;
const DATE: usize = 6;
const MAILBOX: usize = 10;

fn index(key: &str) -> Option<usize> { COLUMNS.iter().position(|c| c.0 == key) }
fn defaults() -> [i32; COUNT] { COLUMNS.map(|c| c.3) }
fn shown_by_default(key: &str) -> bool { !OPTIONAL_COLUMNS.contains(&key) }

pub struct State {
    order: RefCell<Vec<usize>>,
    /// What the user chose. The pane can make the real ones smaller.
    preferred: Cell<[i32; COUNT]>,
    on: Cell<[bool; COUNT]>,
    /// None follows the view.
    mailbox: Cell<Option<bool>>,
    sort: RefCell<(String, bool)>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            order: RefCell::new((0..COUNT).collect()),
            preferred: Cell::new(defaults()),
            on: Cell::new(COLUMNS.map(|c| shown_by_default(c.0))),
            mailbox: Cell::default(),
            sort: RefCell::new(("date".into(), false)),
        }
    }
}

fn split_width(available: i32, preferred: [i32; 2], dragged: Option<(usize, i32)>) -> [i32; 2] {
    let total = available.max(2 * MIN_TEXT);
    let left = match dragged {
        Some((0, width)) => width,
        Some((_, width)) => total - width,
        None => {
            let [a, b] = preferred.map(|w| i64::from(w.max(1)));
            ((i64::from(total) * a + (a + b) / 2) / (a + b)) as i32
        }
    }.clamp(MIN_TEXT, total - MIN_TEXT);
    [left, total - left]
}

/// Real widths for a pane. Hidden columns get 0. A dragged text column writes both preferred widths.
fn fit(pane: i32, on: [bool; COUNT], preferred: &mut [i32; COUNT], date: i32, dragged: Option<(usize, i32)>) -> [i32; COUNT] {
    let mut width = [0; COUNT];
    for i in 0..COUNT { if on[i] { width[i] = preferred[i]; } }
    if on[DATE] && preferred[DATE] == defaults()[DATE] { width[DATE] = date; }
    let mut available = pane - (0..COUNT).filter(|i| ![SUBJECT, FROM, MAILBOX].contains(i)).map(|i| width[i]).sum::<i32>();
    if on[MAILBOX] {
        // The automatic mailbox gives way first.
        if preferred[MAILBOX] == defaults()[MAILBOX] {
            width[MAILBOX] = (available - if on[FROM] { 520 } else { 300 }).clamp(MIN_TEXT, preferred[MAILBOX]);
        }
        available -= width[MAILBOX];
    }
    if on[FROM] {
        [width[SUBJECT], width[FROM]] = split_width(available, [preferred[SUBJECT], preferred[FROM]], dragged);
        if dragged.is_some() { (preferred[SUBJECT], preferred[FROM]) = (width[SUBJECT], width[FROM]); }
    } else {
        width[SUBJECT] = available.max(MIN_TEXT);
    }
    width
}

/// Commands that show or hide a column.
pub fn commands() -> impl Iterator<Item = String> {
    COLUMNS.iter().filter(|c| c.0 != "subject").map(|c| format!("col-{}", c.0))
}

fn columns(gui: &Gui) -> &State { &state(gui).columns }

pub fn install(gui: &Rc<Gui>) {
    let s = columns(gui);
    {
        let saved = gui.state.borrow();
        let mut widths = s.preferred.get();
        for (key, w) in &saved.widths {
            // A negative width comes from the old stretch column.
            if let Some(i) = index(key).filter(|_| *w >= 0) { widths[i] = *w; }
        }
        s.preferred.set(widths);
        let mut order: Vec<usize> = Vec::new();
        for i in saved.order.iter().filter_map(|k| index(k)) { if !order.contains(&i) { order.push(i); } }
        // Older saved layouts lack the newer columns.
        for i in 0..COUNT { if !order.contains(&i) { order.insert(if i == 0 { 0 } else { order.len() }, i); } }
        s.order.replace(order);
        let mut on = s.on.get();
        for (i, (key, ..)) in COLUMNS.iter().enumerate() {
            if *key != "subject" { on[i] = if shown_by_default(key) { !saved.hidden.iter().any(|h| h == key) } else { saved.extra.iter().any(|h| h == key) }; }
        }
        s.on.set(on);
        s.mailbox.set(if saved.hidden.iter().any(|k| k == "mailbox") { Some(false) } else { saved.extra.iter().any(|k| k == "mailbox").then_some(true) });
        if let Some((key, asc)) = saved.sort.as_ref().filter(|(k, _)| sort_key(k).is_some()) { s.sort.replace((key.clone(), *asc)); }
    }
    for (i, (key, ..)) in COLUMNS.iter().enumerate().filter(|(i, _)| *i != SUBJECT) {
        let name = format!("col-{key}");
        gui.commands.check(name.clone(), move |g, _| columns(g).on.get()[i]);
        gui.commands.add(name, move |g, _| toggle(g, i));
    }
    gui.commands.add("reset-columns", |g, _| {
        let s = columns(g);
        s.mailbox.set(None);
        s.on.set(COLUMNS.map(|c| shown_by_default(c.0)));
        s.preferred.set(defaults());
        s.order.replace((0..COUNT).collect());
        follow_view(g);
        layout(g, None);
        g.commands_changed();
        g.save_state();
    });
    gui.commands.add("sort", |g, key| {
        if sort_key(key).is_some() { sort_by(g, key, !matches!(key, "date" | "size" | "flag" | "priority" | "attach")); }
    });
    bridge(gui, |m| {
        let g = gui.weak();
        m.on_resized(move || if let Some(g) = g.upgrade() { layout(&g, None); view::scrolled(&g); });
        let g = gui.weak();
        m.on_sort_by(move |key| if let Some(g) = g.upgrade() {
            let (old, asc) = columns(&g).sort.borrow().clone();
            sort_by(&g, &key, old != key.as_str() || !asc);
        });
        let g = gui.weak();
        m.on_resize_column(move |key, width| if let (Some(g), Some(i)) = (g.upgrade(), index(&key)) { resize(&g, i, width.round() as i32); });
        let g = gui.weak();
        m.on_move_column(move |key, x| if let (Some(g), Some(i)) = (g.upgrade(), index(&key)) { place(&g, i, x); });
    });
    follow_view(gui);
}

pub fn collect_state(gui: &Gui, saved: &mut UiState) {
    let s = columns(gui);
    let on = s.on.get();
    (saved.hidden, saved.extra) = (vec![], vec![]);
    for (i, (key, ..)) in COLUMNS.iter().enumerate().filter(|(i, _)| *i != SUBJECT) {
        let list = match (i, on[i], shown_by_default(key)) {
            (MAILBOX, ..) => match s.mailbox.get() { Some(true) => &mut saved.extra, Some(false) => &mut saved.hidden, None => continue },
            (_, true, false) => &mut saved.extra,
            (_, false, true) => &mut saved.hidden,
            _ => continue,
        };
        list.push((*key).to_owned());
    }
    saved.order = s.order.borrow().iter().map(|&i| COLUMNS[i].0.to_owned()).collect();
    saved.widths = COLUMNS.iter().zip(s.preferred.get()).map(|(c, w)| (c.0.to_owned(), w)).collect();
    saved.sort = Some(s.sort.borrow().clone());
}

pub fn sort(gui: &Gui) -> super::rows::Sort {
    let sort = columns(gui).sort.borrow();
    Some((sort_key(&sort.0)?, sort.1))
}

fn sort_by(gui: &Gui, key: &str, ascending: bool) {
    let next = (key.to_owned(), ascending);
    if sort_key(key).is_none() || columns(gui).sort.replace(next.clone()) == next { return; }
    layout(gui, None);
    load::sort_changed(gui);
    gui.save_state();
}

fn toggle(gui: &Gui, i: usize) {
    let s = columns(gui);
    let mut on = s.on.get();
    on[i] = !on[i];
    s.on.set(on);
    if i == MAILBOX { s.mailbox.set(Some(on[i])); }
    follow_view(gui);
    layout(gui, None);
    gui.commands_changed();
    gui.save_state();
}

/// Mailbox shows by itself where rows of many folders mix.
pub fn follow_view(gui: &Gui) {
    let s = columns(gui);
    let mut on = s.on.get();
    on[MAILBOX] = s.mailbox.get().unwrap_or_else(|| !on[0] && (thurn_app::search::explicit_scope(&crate::mail::folders::query(gui))
        || matches!(gui.view.get(), View::Unified(_) | View::Vip(_) | View::Flagged(_))));
    if on == s.on.replace(on) { return; }
    layout(gui, None);
    gui.commands_changed();
}

fn resize(gui: &Gui, i: usize, width: i32) {
    let s = columns(gui);
    let mut widths = s.preferred.get();
    widths[i] = width.max(MIN_WIDTH);
    s.preferred.set(widths);
    let text = [SUBJECT, FROM].iter().position(|&c| c == i);
    layout(gui, text.map(|t| (t, widths[i])));
}

/// Drop a dragged header at `x`.
fn place(gui: &Gui, i: usize, x: f32) {
    let shown: Vec<_> = slint::Model::iter(&bridge(gui, |m| m.get_columns())).collect();
    let before = shown.iter().filter(|c| c.key != COLUMNS[i].0).find(|c| x < c.place.x + c.place.width / 2.).and_then(|c| index(&c.key));
    {
        let mut order = columns(gui).order.borrow_mut();
        order.retain(|&c| c != i);
        let at = match before {
            Some(b) => order.iter().position(|&c| c == b).unwrap_or(order.len()),
            // After the last visible one.
            None => shown.iter().rfind(|c| c.key != COLUMNS[i].0).and_then(|c| index(&c.key)).and_then(|l| order.iter().position(|&c| c == l)).map_or(0, |p| p + 1),
        };
        order.insert(at, i);
    }
    layout(gui, None);
    gui.save_state();
}

/// Fit the columns to the pane and show them.
fn layout(gui: &Gui, dragged: Option<(usize, i32)>) {
    let s = columns(gui);
    let (pane, date) = bridge(gui, |m| (m.get_width() as i32, m.get_date_width() as i32));
    if pane <= 0 { return; }
    let mut preferred = s.preferred.get();
    let widths = fit(pane, s.on.get(), &mut preferred, date, dragged);
    s.preferred.set(preferred);
    let (sorted, asc) = s.sort.borrow().clone();
    let (mut x, mut at, mut shown) = (0., Places::default(), vec![]);
    for &i in s.order.borrow().iter().filter(|&&i| widths[i] > 0) {
        let (key, title, label, _) = COLUMNS[i];
        let place = Place { x, width: widths[i] as f32 };
        x += place.width;
        *match key {
            "account-color" => &mut at.account_color,
            "flag" => &mut at.flag,
            "status" => &mut at.status,
            "subject" => &mut at.subject,
            "from" => &mut at.from,
            "to" => &mut at.to,
            "date" => &mut at.date,
            "size" => &mut at.size,
            "tags" => &mut at.tags,
            "account" => &mut at.account,
            "mailbox" => &mut at.mailbox,
            "attach" => &mut at.attach,
            _ => &mut at.priority,
        } = place.clone();
        shown.push(Column {
            key: key.into(), title: SharedString::from(title), label: label.into(), narrow: NARROW.contains(&key),
            sorted: if sorted != key { 0 } else if asc { 1 } else { -1 }, place,
        });
    }
    bridge(gui, |m| {
        m.set_at(at);
        m.set_columns_width(x);
        // Same columns keep their header cells, so a drag goes on.
        let old = m.get_columns();
        if slint::Model::iter(&old).map(|c| c.key).eq(shown.iter().map(|c| c.key.clone())) {
            for (i, c) in shown.into_iter().enumerate() { slint::Model::set_row_data(&old, i, c); }
        } else {
            m.set_columns(ModelRc::new(VecModel::from(shown)));
        }
    });
}

#[test]
fn text_columns_fill_the_pane() {
    let mut on = COLUMNS.map(|c| shown_by_default(c.0));
    let mut preferred = defaults();
    let wide = fit(1100, on, &mut preferred, 120, None);
    assert_eq!(wide.iter().sum::<i32>(), 1100);
    let narrow = fit(810, on, &mut preferred, 120, None);
    assert_eq!(narrow.iter().sum::<i32>(), 810);
    assert!(narrow[SUBJECT] < wide[SUBJECT] && narrow[FROM] < wide[FROM] && narrow[MAILBOX] < 140);
    preferred[MAILBOX] = 110;
    assert_eq!(fit(810, on, &mut preferred, 120, None)[MAILBOX], 110);
    let dragged = fit(810, on, &mut preferred, 120, Some((0, 170)));
    assert_eq!((dragged[SUBJECT], preferred[SUBJECT], preferred[FROM]), (170, 170, dragged[FROM]));
    on[FROM] = false;
    assert_eq!(fit(810, on, &mut preferred, 120, None)[SUBJECT], 170 + dragged[FROM]);
    on[FROM] = true;
    assert_eq!(fit(810, on, &mut preferred, 120, None), dragged);
    // A pane too small for the text keeps it readable and scrolls.
    assert_eq!(fit(100, on, &mut preferred, 120, None)[SUBJECT..=FROM].iter().sum::<i32>(), 2 * MIN_TEXT);
}
