//! Display pending calendar messages, responses from other devices, and the outcome of
//! calendar actions. Selecting an entry shows the event and its changes.

use crate::Gui;
use crate::msgwin;
use gtk::glib;
use gtk::prelude::*;
use thurn_core::calendar_activity::{self as act, Incoming, Record};
use thurn_core::invite::{self, Elsewhere};
use std::cell::RefCell;
use std::rc::{Rc, Weak};

#[derive(Clone)]
enum Item {
    Answer(Elsewhere),
    Arrived(Box<Incoming>),
    Done(Record),
}

pub(crate) struct CalActivity {
    pub window: gtk::Window,
    list: gtk::ListBox,
    detail: gtk::Box,
    items: RefCell<Vec<Item>>,
    gui: Weak<Gui>,
    refresh_state: std::cell::Cell<Refresh>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Refresh {
    #[default]
    Idle,
    Loading,
    Again,
}

impl Refresh {
    fn begin(state: &std::cell::Cell<Self>) -> bool {
        let start = state.get() == Self::Idle;
        state.set(if start { Self::Loading } else { Self::Again });
        start
    }

    fn end(state: &std::cell::Cell<Self>) -> bool {
        state.take() == Self::Again
    }
}

impl Gui {
    pub(crate) fn calendar_activity(self: &Rc<Self>) {
        if let Some(w) = self.calact_win.borrow().as_ref() {
            w.window.present();
            w.refresh();
            return;
        }
        let window = gtk::Window::builder().title("Calendar Activity — thurn").default_width(980).default_height(620).build();
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Single);
        list.add_css_class("navigation-sidebar");
        let detail = gtk::Box::new(gtk::Orientation::Vertical, 8);
        detail.set_margin_start(14);
        detail.set_margin_end(14);
        detail.set_margin_top(10);
        detail.set_margin_bottom(10);
        let left = gtk::ScrolledWindow::builder().child(&list).hscrollbar_policy(gtk::PolicyType::Never).width_request(380).build();
        let right = gtk::ScrolledWindow::builder().child(&detail).hscrollbar_policy(gtk::PolicyType::Never).hexpand(true).build();
        let paned = gtk::Paned::builder().start_child(&left).end_child(&right).position(400).vexpand(true).build();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bar.set_margin_start(8);
        bar.set_margin_end(8);
        bar.set_margin_top(6);
        bar.set_halign(gtk::Align::End);
        let reload = gtk::Button::with_label("Refresh");
        bar.append(&reload);
        root.append(&bar);
        root.append(&paned);
        window.set_child(Some(&root));
        let me = Rc::new(CalActivity { window: window.clone(), list: list.clone(), detail, items: RefCell::new(vec![]), gui: Rc::downgrade(self), refresh_state: Default::default() });
        let w = Rc::downgrade(&me);
        list.connect_row_selected(move |_, row| {
            if let (Some(me), Some(row)) = (w.upgrade(), row) {
                let i = row.widget_name().parse::<usize>().ok();
                let item = i.and_then(|i| me.items.borrow().get(i).cloned());
                if let Some(item) = item {
                    me.show(&item);
                }
            }
        });
        let w = Rc::downgrade(&me);
        reload.connect_clicked(move |_| {
            if let Some(me) = w.upgrade() {
                me.refresh();
            }
        });
        let g = Rc::downgrade(self);
        window.connect_close_request(move |_| {
            if let Some(g) = g.upgrade() {
                g.calact_win.borrow_mut().take();
            }
            glib::Propagation::Proceed
        });
        *self.calact_win.borrow_mut() = Some(me.clone());
        me.refresh();
        window.present();
    }
}

type Pending = Result<(Vec<Elsewhere>, Vec<Incoming>), String>;

impl CalActivity {
    /// Read invitation files in the background before populating the activity list.
    pub fn refresh(self: &Rc<Self>) {
        let Some(g) = self.gui.upgrade() else { return };
        let (cfg, paths) = (g.pim_config(), g.paths.clone());
        self.load(move || (
            act::pending(&cfg, &paths).map_err(|e| format!("{e:#}")),
            act::history(&paths, 2000).unwrap_or_default()
        ));
    }

    fn load(self: &Rc<Self>, job: impl FnOnce() -> (Pending, Vec<Record>) + Send + 'static) {
        if !Refresh::begin(&self.refresh_state) { return; }
        let w = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(job).await;
            let Some(me) = w.upgrade() else { return };
            if Refresh::end(&me.refresh_state) { return me.refresh(); }
            let (pending, history) = result.unwrap_or_else(|_| (Err("Worker interrupted".into()), vec![]));
            me.fill(pending, history);
        });
    }

    fn fill(self: &Rc<Self>, pending: Pending, history: Vec<Record>) {
        let was = self.list.selected_row().map(|r| r.widget_name().to_string());
        while let Some(c) = self.list.first_child() {
            self.list.remove(&c);
        }
        let mut items = vec![];
        let (answers, arrived) = match pending {
            Ok(p) => p,
            Err(e) => {
                self.list.append(&header(&format!("Unable to load pending calendar activity: {e}")));
                (vec![], vec![])
            }
        };
        let waiting = answers.len() + arrived.len();
        self.list.append(&header(&if waiting == 0 { "Nothing waiting for you".to_string() } else { format!("Waiting for you ({waiting})") }));
        for e in answers {
            let sub = format!(
                "Answered on another device: {} → {} · not mailed by thurn",
                status(&e.was),
                status(&e.partstat)
            );
            self.list.append(&row(items.len(), "⇡", &e.summary, &sub, false));
            items.push(Item::Answer(e));
        }
        for i in arrived {
            let sub = format!("{} from {} · {}", act::method_name(&i.inv.method, ""), act::from_of(&i.inv), when(i.at));
            self.list.append(&row(items.len(), "⇣", &i.inv.summary, &sub, !i.warnings.is_empty()));
            items.push(Item::Arrived(Box::new(i)));
        }
        self.list.append(&header(if history.is_empty() { "No history yet" } else { "History" }));
        for r in history {
            let arrow = if r.direction == "in" { "⇣" } else { "⇡" };
            let who = match (r.people.is_empty(), r.direction.as_str()) {
                (true, _) => String::new(),
                (false, "in") => format!(" · from {}", r.people),
                _ => format!(" · to {}", r.people),
            };
            let sub = format!("{}: {} · {}{who}", r.what(), r.outcome, when(r.at));
            self.list.append(&row(items.len(), arrow, &r.summary, &sub, r.outcome.starts_with("failed")));
            items.push(Item::Done(r));
        }
        *self.items.borrow_mut() = items;
        let mut c = self.list.first_child();
        let mut first = None;
        while let Some(w) = c {
            c = w.next_sibling();
            if let Ok(r) = w.downcast::<gtk::ListBoxRow>()
                && r.is_selectable()
            {
                if Some(r.widget_name().to_string()) == was {
                    self.list.select_row(Some(&r));
                    return;
                }
                first.get_or_insert(r);
            }
        }
        match first {
            Some(r) => self.list.select_row(Some(&r)),
            None => self.clear_detail(),
        }
    }

    fn clear_detail(&self) {
        while let Some(c) = self.detail.first_child() {
            self.detail.remove(&c);
        }
    }

    fn show(self: &Rc<Self>, item: &Item) {
        self.clear_detail();
        let Some(g) = self.gui.upgrade() else { return };
        let d = &self.detail;
        let title = |t: &str| gtk::Label::builder().label(t).xalign(0.0).wrap(true).selectable(true).css_classes(["title-2"]).build();
        let line = |k: &str, v: &str| {
            let b = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            b.append(&gtk::Label::builder().label(k).xalign(1.0).width_chars(12).yalign(0.0).css_classes(["dim"]).build());
            b.append(&gtk::Label::builder().label(v).xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).selectable(true).hexpand(true).build());
            b
        };
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        buttons.set_margin_top(8);
        match item {
            Item::Answer(e) => {
                d.append(&title(&e.summary));
                d.append(&line("Waiting", "Your answer changed outside thurn"));
                d.append(&line("Your answer", &format!("{} → {}", status(&e.was), status(&e.partstat))));
                d.append(&line("Calendar", &e.calendar));
                d.append(&line("Your address", &e.email));
                self.event_lines(&g, &e.account, &e.uid);
                d.append(&note("Choose Don't Send if another device already notified the organizer. Send uses the address above and saves a copy in Sent."));
                let send = gtk::Button::with_label("Send Answer");
                send.add_css_class("suggested-action");
                let keep = gtk::Button::with_label("Don't Send");
                buttons.append(&send);
                buttons.append(&keep);
                let (w, e2) = (Rc::downgrade(self), e.clone());
                send.connect_clicked(move |_| {
                    let Some(me) = w.upgrade() else { return };
                    let Some(g) = me.gui.upgrade() else { return };
                    let e3 = e2.clone();
                    g.invite_job("Sending your answer", move |cfg, paths| thurn_core::send::block_on(invite::send_elsewhere(&cfg, &paths, &e3)));
                });
                let (w, e2) = (Rc::downgrade(self), e.clone());
                keep.connect_clicked(move |_| {
                    let Some(me) = w.upgrade() else { return };
                    let Some(g) = me.gui.upgrade() else { return };
                    if let Err(err) = invite::keep_elsewhere(&g.paths, &e2) {
                        g.set_status(&format!("{err:#}"), true);
                    }
                    me.refresh();
                });
            }
            Item::Arrived(i) => {
                d.append(&title(&i.inv.summary));
                d.append(&line("Waiting", &format!("{} from {}", act::method_name(&i.inv.method, ""), act::from_of(&i.inv))));
                d.append(&line("Arrived", &when(i.at)));
                if let Some((_, account, folder)) = &i.message {
                    d.append(&line("Message", &format!("{} · {folder}", g.account_label(&account))));
                }
                changes_box(d, &i.changes);
                if !i.warnings.is_empty() {
                    let w = gtk::Box::new(gtk::Orientation::Vertical, 2);
                    w.add_css_class("banner");
                    w.add_css_class("warn");
                    for t in &i.warnings {
                        w.append(&gtk::Label::builder().label(format!("! {t}")).xalign(0.0).wrap(true).build());
                    }
                    d.append(&w);
                }
                self.event_lines(&g, &i.inv.receiving_account, &i.inv.uid);
                d.append(&note("No reply sent. Open the message to respond. Dismiss skips this invitation, including automatic updates."));
                if let Some((id, _, _)) = i.message {
                    let open = gtk::Button::with_label("Open Message");
                    open.add_css_class("suggested-action");
                    let gw = Rc::downgrade(&g);
                    open.connect_clicked(move |_| open_message(&gw, id));
                    buttons.append(&open);
                }
                let dismiss = gtk::Button::with_label("Dismiss");
                let (w, i2) = (Rc::downgrade(self), i.clone());
                dismiss.connect_clicked(move |_| {
                    let Some(me) = w.upgrade() else { return };
                    let Some(g) = me.gui.upgrade() else { return };
                    if let Err(err) = act::dismiss(&g.paths, &i2) {
                        g.set_status(&format!("{err:#}"), true);
                    }
                    me.refresh();
                });
                buttons.append(&dismiss);
            }
            Item::Done(r) => {
                d.append(&title(&r.summary));
                d.append(&line("What", &r.what()));
                d.append(&line(if r.direction == "in" { "Arrived" } else { "Mail" }, &format!("{} · {}", if r.direction == "in" { "received" } else { "outgoing" }, r.outcome)));
                d.append(&line("When", &when(r.at)));
                if !r.people.is_empty() {
                    d.append(&line(if r.direction == "in" { "From" } else { "To" }, &r.people));
                }
                if !r.account.is_empty() {
                    d.append(&line("Account", &r.account));
                }
                changes_box(d, &r.detail.lines().map(str::to_string).collect::<Vec<_>>());
                self.event_lines(&g, &r.account, &r.uid);
                // Use the Sent copy for outgoing activity and the received copy for incoming
                // activity.
                let id = if !r.message_id.is_empty() {
                    g.store.find_message_id(&r.message_id).ok().flatten().map(|(id, _)| id)
                } else if !r.file.is_empty() {
                    g.store.invite_mail(&r.file).ok().flatten().map(|m| m.0)
                } else {
                    None
                };
                if let Some(id) = id {
                    let open = gtk::Button::with_label(if r.direction == "out" { "View in Sent" } else { "Open Message" });
                    let gw = Rc::downgrade(&g);
                    open.connect_clicked(move |_| open_message(&gw, id));
                    buttons.append(&open);
                } else if r.direction == "out" && r.outcome == "sent" {
                    d.append(&note("The Sent copy reaches this list after the next sync."));
                }
            }
        }
        d.append(&buttons);
    }

    /// Describe the current calendar copy when comparing an incoming change.
    fn event_lines(&self, g: &Rc<Gui>, account: &str, uid: &str) {
        let d = &self.detail;
        let head = gtk::Label::builder().label("In your calendar").xalign(0.0).css_classes(["heading"]).margin_top(10).build();
        d.append(&head);
        let matches = invite::existing(&g.pim_config(), &g.store, account, uid).unwrap_or_default();
        match matches.as_slice() {
            [(o, c)] => {
                let Some(inv) = invite::parse(&o.ical.to_string()) else { return };
                let mut t = vec![format!("Calendar: {} ({})", c.name, g.account_label(&c.account))];
                if let (Some(s), Some(e)) = (inv.start, inv.end) {
                    t.push(format!("When: {} – {}{}", s.strftime("%a %-d %b %Y %H:%M"), e.strftime("%H:%M"), if inv.recurring { " (repeats)" } else { "" }));
                }
                if !inv.location.is_empty() {
                    t.push(format!("Where: {}", inv.location));
                }
                if let Some(o) = &inv.organizer {
                    t.push(format!("Organizer: {}", o.name.as_ref().map(|n| format!("{n} <{}>", o.email)).unwrap_or(o.email.clone())));
                }
                for p in &inv.attendees {
                    t.push(format!("  {} — {}", p.name.as_ref().map(|n| format!("{n} <{}>", p.email)).unwrap_or(p.email.clone()), p.status()));
                }
                d.append(&gtk::Label::builder().label(t.join("\n")).xalign(0.0).wrap(true).selectable(true).build());
            }
            [_, _, ..] => d.append(&note("Multiple calendars contain this event.")),
            _ => d.append(&gtk::Label::builder().label("Not in your calendars.").xalign(0.0).css_classes(["dim"]).build()),
        }
    }
}

fn open_message(g: &Weak<Gui>, id: i64) {
    let Some(g) = g.upgrade() else { return };
    match g.store.row(id) {
        Ok(Some(r)) => msgwin::MessageWindow::open(&g, r),
        _ => g.set_status("Message no longer available", true),
    }
}

fn changes_box(d: &gtk::Box, lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    d.append(&gtk::Label::builder().label("Message details").xalign(0.0).css_classes(["heading"]).margin_top(10).build());
    for l in lines {
        d.append(&gtk::Label::builder().label(l).xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).selectable(true).build());
    }
}

fn note(text: &str) -> gtk::Label {
    gtk::Label::builder().label(text).xalign(0.0).wrap(true).css_classes(["dim"]).margin_top(10).build()
}

fn header(text: &str) -> gtk::ListBoxRow {
    let r = gtk::ListBoxRow::builder().selectable(false).activatable(false).build();
    r.set_child(Some(&gtk::Label::builder().label(text).xalign(0.0).css_classes(["heading"]).margin_top(8).margin_bottom(4).margin_start(6).build()));
    r
}

fn row(index: usize, arrow: &str, title: &str, sub: &str, warn: bool) -> gtk::ListBoxRow {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    b.set_margin_top(3);
    b.set_margin_bottom(3);
    let a = gtk::Label::builder().label(arrow).yalign(0.0).build();
    if warn {
        a.add_css_class("error");
    }
    b.append(&a);
    let t = gtk::Box::new(gtk::Orientation::Vertical, 1);
    t.append(&gtk::Label::builder().label(title).xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["heading"]).build());
    t.append(&gtk::Label::builder().label(sub).xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["dim", "caption"]).build());
    b.append(&t);
    let r = gtk::ListBoxRow::new();
    r.set_widget_name(&index.to_string());
    r.set_child(Some(&b));
    r
}

fn status(partstat: &str) -> &'static str {
    invite::Person { email: String::new(), name: None, partstat: partstat.to_string() }.status()
}

fn when(t: i64) -> String {
    thurn_core::format_local(t, "%a %-d %b %Y %H:%M")
}

#[test]
#[ignore = "requires an isolated GTK display and an empty temporary THURN_HOME"]
fn refresh_after_interruption() -> anyhow::Result<()> {
    use crate::live::tests::{test_mailboxes, wait};
    let (_app, gui, ..) = test_mailboxes()?;
    gui.calendar_activity();
    let activity = gui.calact_win.borrow().clone().unwrap();
    activity.refresh();
    activity.refresh();
    assert!(activity.refresh_state.get() == Refresh::Again);
    wait(|| activity.refresh_state.get() == Refresh::Idle);
    activity.load(|| panic!("interrupted"));
    wait(|| activity.refresh_state.get() == Refresh::Idle);
    let failed = || crate::local_pim_test::find(activity.list.upcast_ref(),
        &|l: &gtk::Label| l.text().contains("Worker interrupted")).is_some();
    assert!(failed());
    activity.refresh();
    wait(|| activity.refresh_state.get() == Refresh::Idle);
    assert!(!failed());
    let (release, blocked) = std::sync::mpsc::channel();
    let (finished, done) = std::sync::mpsc::channel();
    activity.load(move || {
        blocked.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        finished.send(()).unwrap();
        (Err("obsolete result".into()), vec![])
    });
    activity.window.close();
    let weak = Rc::downgrade(&activity);
    drop(activity);
    gui.calendar_activity();
    let other = gui.calact_win.borrow().clone().unwrap();
    wait(|| other.refresh_state.get() == Refresh::Idle);
    release.send(())?;
    wait(|| done.try_recv().is_ok());
    glib::MainContext::default().block_on(glib::timeout_future(std::time::Duration::from_millis(50)));
    assert!(weak.upgrade().is_none());
    assert!(crate::local_pim_test::find(other.list.upcast_ref(),
        &|l: &gtk::Label| l.text().contains("obsolete result")).is_none());
    gui.window.close();
    Ok(())
}

#[test]
fn refresh_coalesces_until_end() {
    let state = std::cell::Cell::default();
    assert!(Refresh::begin(&state));
    for _ in 0..5 { assert!(!Refresh::begin(&state)); }
    assert!(Refresh::end(&state));
    assert!(Refresh::begin(&state));
    assert!(!Refresh::end(&state));
}
