//! Calendar Activity window: messages and answers that wait, and past actions.
use super::{jobs::invite_job, ui};
use crate::{Gui, addresses::strings, windows::Frame};
use slint::{ModelRc, VecModel};
use std::{cell::{Cell, RefCell}, rc::{Rc, Weak}};
use thurn_app::{jobs::work, runtime};
use thurn_mail::send::block_on;
use thurn_pim::{calendar_activity::{self as act, Incoming, Record}, invite::{self, Elsewhere, Person}};
use ui::PartKind;

crate::screen!(crate::ui::calendar => CalendarActivityWindow);

#[derive(Clone)]
enum Item {
    Answer(Elsewhere),
    Arrived(Box<Incoming>),
    Done(Record),
}

/// Buttons under the details.
#[derive(Clone)]
enum Action { Send, Keep, Open(i64), Dismiss }

pub struct Activity {
    window: ui::CalendarActivityWindow,
    frame: Rc<Frame>,
    gui: Weak<Gui>,
    /// One per row. None is a heading.
    items: RefCell<Vec<Option<Item>>>,
    actions: RefCell<Vec<Action>>,
    loading: Cell<Refresh>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
enum Refresh {
    #[default]
    Idle,
    Loading,
    Again,
}

impl Refresh {
    fn begin(state: &Cell<Self>) -> bool {
        let start = state.get() == Self::Idle;
        state.set(if start { Self::Loading } else { Self::Again });
        start
    }

    fn end(state: &Cell<Self>) -> bool { state.take() == Self::Again }
}

type Pending = Result<(Vec<Elsewhere>, Vec<Incoming>), String>;

fn current(g: &Gui) -> Option<Rc<Activity>> { g.calendar.events.activity.borrow().clone() }

pub fn refresh(g: &Gui) { if let Some(a) = current(g) { a.refresh(); } }

pub fn show(g: &Gui) {
    if let Some(a) = current(g) {
        a.frame.present();
        return a.refresh();
    }
    let window = match ui::CalendarActivityWindow::new() {
        Ok(window) => window,
        Err(e) => return log::error!("cannot open calendar activity: {e}"),
    };
    let frame = g.open(&window, None);
    let me = Rc::new(Activity { window, frame, gui: g.weak(), items: Default::default(), actions: Default::default(), loading: Default::default() });
    let weak = Rc::downgrade(&me);
    me.window.on_refresh(move || if let Some(me) = weak.upgrade() { me.refresh(); });
    let weak = Rc::downgrade(&me);
    me.window.on_selected(move |i| if let Some(me) = weak.upgrade() { me.show(i); });
    let weak = Rc::downgrade(&me);
    me.window.on_act(move |i| if let Some(me) = weak.upgrade() { me.act(i as usize); });
    let weak = g.weak();
    me.frame.on_closed(move || if let Some(g) = weak.upgrade() { g.calendar.events.activity.take(); });
    g.calendar.events.activity.replace(Some(me.clone()));
    me.refresh();
}

fn status(partstat: &str) -> &'static str { Person { email: String::new(), name: None, partstat: partstat.into() }.status() }

fn when(t: i64) -> String { thurn_base::format_local(t, "%a %-d %b %Y %H:%M") }

fn header(text: impl Into<slint::SharedString>) -> ui::ActivityRow { ui::ActivityRow { header: true, title: text.into(), ..Default::default() } }

fn row(arrow: &str, title: &str, note: String, warn: bool) -> ui::ActivityRow {
    ui::ActivityRow { header: false, arrow: arrow.into(), title: super::feed::line(title), note: super::feed::line(&note), warn }
}

fn person(p: &Person) -> String { p.name.as_ref().map_or_else(|| p.email.clone(), |n| format!("{n} <{}>", p.email)) }

#[derive(Default)]
struct Parts(Vec<ui::Part>);

impl Parts {
    fn add(&mut self, kind: PartKind, text: &str) { self.0.push(ui::Part { kind, caption: "".into(), text: text.into() }); }
    fn line(&mut self, caption: &str, text: &str) { self.0.push(ui::Part { kind: PartKind::Line, caption: caption.into(), text: text.into() }); }
    fn changes<'a>(&mut self, lines: impl Iterator<Item = &'a str>) {
        for (i, line) in lines.enumerate() {
            if i == 0 { self.add(PartKind::Heading, "Message details"); }
            self.add(PartKind::Text, line);
        }
    }
}

impl Activity {
    /// Invitation files are read on a worker.
    fn refresh(self: &Rc<Self>) {
        let Some(g) = self.gui.upgrade() else { return };
        let (cfg, paths) = (g.cfg(), g.paths.clone());
        self.load(move || (act::pending(&cfg, &paths).map_err(|e| format!("{e:#}")), act::history(&paths, 2000).unwrap_or_default()));
    }

    fn load(self: &Rc<Self>, job: impl FnOnce() -> (Pending, Vec<Record>) + Send + 'static) {
        if !Refresh::begin(&self.loading) { return; }
        let weak = Rc::downgrade(self);
        runtime::spawn(async move {
            let result = work("activity", job).await;
            let Some(me) = weak.upgrade() else { return };
            if Refresh::end(&me.loading) { return me.refresh(); }
            let (pending, history) = result.unwrap_or_else(|e| (Err(e), vec![]));
            me.fill(pending, history);
        });
    }

    fn fill(&self, pending: Pending, history: Vec<Record>) {
        // The same place in the list stays selected, headings not counted.
        let nth = |items: &[Option<Item>], row: i32| items.iter().take(row.max(0) as usize).flatten().count();
        let was = (self.window.get_current() >= 0).then(|| nth(&self.items.borrow(), self.window.get_current()));
        let (mut rows, mut items) = (vec![], vec![]);
        let (answers, arrived) = pending.unwrap_or_else(|e| {
            rows.push(header(format!("Unable to load pending calendar activity: {e}")));
            items.push(None);
            (vec![], vec![])
        });
        let waiting = answers.len() + arrived.len();
        rows.push(header(if waiting == 0 { "Nothing waiting for you".to_owned() } else { format!("Waiting for you ({waiting})") }));
        items.push(None);
        for e in answers {
            rows.push(row("↑", &e.summary, format!("Answered on another device: {} → {} · not mailed by thurn", status(&e.was), status(&e.partstat)), false));
            items.push(Some(Item::Answer(e)));
        }
        for i in arrived {
            rows.push(row("↓", &i.inv.summary, format!("{} from {} · {}", act::method_name(&i.inv.method), act::from_of(&i.inv), when(i.at)), !i.warnings.is_empty()));
            items.push(Some(Item::Arrived(Box::new(i))));
        }
        rows.push(header(if history.is_empty() { "No history yet" } else { "History" }));
        items.push(None);
        for r in history {
            let incoming = r.direction == "in";
            let who = if r.people.is_empty() { String::new() } else { format!(" · {} {}", if incoming { "from" } else { "to" }, r.people) };
            rows.push(row(if incoming { "↓" } else { "↑" }, &r.summary, format!("{}: {} · {}{who}", r.what(), r.outcome, when(r.at)), r.outcome.starts_with("failed")));
            items.push(Some(Item::Done(r)));
        }
        let mut places = items.iter().enumerate().filter(|(_, i)| i.is_some()).map(|(i, _)| i as i32);
        let first = places.clone().next();
        let current = was.and_then(|n| places.nth(n)).or(first).unwrap_or(-1);
        self.items.replace(items);
        self.window.set_rows(ModelRc::new(VecModel::from(rows)));
        self.window.set_current(current);
        self.show(current);
    }

    fn show(&self, row: i32) {
        let item = self.items.borrow().get(usize::try_from(row).unwrap_or(usize::MAX)).cloned().flatten();
        let mut d = Parts::default();
        let mut buttons: Vec<(&str, Action)> = vec![];
        let mut primary = 0;
        if let (Some(item), Some(g)) = (item, self.gui.upgrade()) {
            match item {
                Item::Answer(e) => {
                    d.add(PartKind::Title, &e.summary);
                    d.line("Waiting", "Your answer changed outside thurn");
                    d.line("Your answer", &format!("{} → {}", status(&e.was), status(&e.partstat)));
                    d.line("Calendar", &e.calendar);
                    d.line("Your address", &e.email);
                    event_lines(&g, &mut d, &e.account, &e.uid);
                    d.add(PartKind::Dim, "Choose Don't Send if another device already notified the organizer. Send uses the address above and saves a copy in Sent.");
                    buttons.extend([("Send Answer", Action::Send), ("Don't Send", Action::Keep)]);
                }
                Item::Arrived(i) => {
                    d.add(PartKind::Title, &i.inv.summary);
                    d.line("Waiting", &format!("{} from {}", act::method_name(&i.inv.method), act::from_of(&i.inv)));
                    d.line("Arrived", &when(i.at));
                    if let Some((_, account, folder)) = &i.message { d.line("Message", &format!("{} · {folder}", g.account_label(account))); }
                    d.changes(i.changes.iter().map(String::as_str));
                    for text in &i.warnings { d.add(PartKind::Warning, text); }
                    event_lines(&g, &mut d, &i.inv.receiving_account, &i.inv.uid);
                    d.add(PartKind::Dim, "No reply sent. Open the message to respond. Dismiss skips this invitation, including automatic updates.");
                    if let Some((id, _, _)) = i.message { buttons.push(("Open Message", Action::Open(id))); } else { primary = -1; }
                    buttons.push(("Dismiss", Action::Dismiss));
                }
                Item::Done(r) => {
                    let incoming = r.direction == "in";
                    d.add(PartKind::Title, &r.summary);
                    d.line("What", r.what());
                    d.line(if incoming { "Arrived" } else { "Mail" }, &format!("{} · {}", if incoming { "received" } else { "outgoing" }, r.outcome));
                    d.line("When", &when(r.at));
                    if !r.people.is_empty() { d.line(if incoming { "From" } else { "To" }, &r.people); }
                    if !r.account.is_empty() { d.line("Account", &r.account); }
                    d.changes(r.detail.lines());
                    event_lines(&g, &mut d, &r.account, &r.uid);
                    // Outgoing entries show the Sent copy, incoming ones the received mail.
                    let id = if !r.message_id.is_empty() { g.store.find_message_id(&r.message_id).ok().flatten().map(|(id, _)| id) }
                        else if !r.file.is_empty() { g.store.invite_mail(&r.file).ok().flatten().map(|m| m.0) }
                        else { None };
                    primary = -1;
                    if let Some(id) = id { buttons.push((if r.direction == "out" { "View in Sent" } else { "Open Message" }, Action::Open(id))); }
                    else if r.direction == "out" && r.outcome == "sent" { d.add(PartKind::Dim, "The Sent copy reaches this list after the next sync."); }
                }
            }
        }
        let (texts, actions): (Vec<_>, Vec<_>) = buttons.into_iter().map(|(t, a)| (t.to_owned(), a)).unzip();
        self.actions.replace(actions);
        self.window.set_parts(ModelRc::new(VecModel::from(d.0)));
        self.window.set_primary(primary);
        self.window.set_buttons(strings(texts));
    }

    fn act(self: &Rc<Self>, i: usize) {
        let item = self.items.borrow().get(self.window.get_current().max(0) as usize).cloned().flatten();
        let (Some(g), Some(item), Some(action)) = (self.gui.upgrade(), item, self.actions.borrow().get(i).cloned()) else { return };
        let done = match (action, item) {
            (Action::Open(id), _) => return match g.store.row(id) {
                Ok(Some(row)) => g.open_message(row),
                _ => g.set_status("Message no longer available", true),
            },
            (Action::Send, Item::Answer(e)) => return invite_job(&g, "Sending your answer", move |cfg, paths| block_on(invite::send_elsewhere(cfg, paths, &e))),
            (Action::Keep, Item::Answer(e)) => invite::keep_elsewhere(&g.paths, &e),
            (Action::Dismiss, Item::Arrived(i)) => act::dismiss(&g.paths, &i),
            _ => return,
        };
        if let Err(e) = done { g.set_status(&format!("{e:#}"), true); }
        self.refresh();
    }
}

/// The stored event, to compare with the message.
fn event_lines(g: &Gui, d: &mut Parts, account: &str, uid: &str) {
    d.add(PartKind::Heading, "In your calendar");
    let found = invite::existing(&g.cfg(), &g.store, account, uid).unwrap_or_default();
    match found.as_slice() {
        [(o, c)] => {
            let Some(inv) = invite::parse(&o.ical.to_string()) else { return };
            let mut lines = vec![format!("Calendar: {} ({})", c.name, g.account_label(&c.account))];
            if let (Some(s), Some(e)) = (inv.start, inv.end) {
                lines.push(format!("When: {} – {}{}", s.strftime("%a %-d %b %Y %H:%M"), e.strftime("%H:%M"), if inv.recurring { " (repeats)" } else { "" }));
            }
            if !inv.location.is_empty() { lines.push(format!("Where: {}", inv.location)); }
            if let Some(o) = &inv.organizer { lines.push(format!("Organizer: {}", person(o))); }
            lines.extend(inv.attendees.iter().map(|p| format!("  {} — {}", person(p), p.status())));
            d.add(PartKind::Text, &lines.join("\n"));
        }
        [] => d.add(PartKind::Dim, "Not in your calendars."),
        _ => d.add(PartKind::Dim, "Multiple calendars contain this event."),
    }
}

#[test]
fn refresh_survives_interruption_and_close() -> anyhow::Result<()> {
    use slint::Model;
    let s = crate::testing::Session::new(1)?;
    s.db.add_calendar_log(&Record { summary: "Lunch".into(), people: "bob@example.org".into(), ..Record::new("out", "sent", "REQUEST") })?;
    s.run("calendar-activity");
    let a = current(&s.gui).unwrap();
    // Requests during a load end in one more load.
    a.refresh();
    a.refresh();
    assert_eq!(a.loading.get(), Refresh::Again);
    let idle = |a: &Activity| s.wait(|| a.loading.get() == Refresh::Idle);
    idle(&a);
    assert_eq!(a.window.get_rows().row_count(), 3);
    assert!(a.window.get_current() == 2 && a.window.get_parts().iter().any(|p| p.text.starts_with("The Sent copy")));
    s.shot(&a.window, "test-activity");
    a.load(|| panic!("interrupted"));
    idle(&a);
    let failed = |a: &Activity, text: &str| a.window.get_rows().iter().any(|r| r.title.contains(text));
    assert!(failed(&a, "Worker interrupted"));
    a.refresh();
    idle(&a);
    assert!(!failed(&a, "Worker interrupted"));
    let (release, blocked) = std::sync::mpsc::channel::<()>();
    a.load(move || {
        let _ = blocked.recv_timeout(std::time::Duration::from_secs(10));
        (Err("obsolete result".into()), vec![])
    });
    a.frame.close();
    let weak = Rc::downgrade(&a);
    drop(a);
    s.wait(|| weak.upgrade().is_none());
    s.run("calendar-activity");
    release.send(())?;
    let a = current(&s.gui).unwrap();
    idle(&a);
    assert!(!failed(&a, "obsolete result"));
    Ok(())
}
