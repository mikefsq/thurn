//! Event editing shared by the calendar overlay and the standalone window.
use super::{dialogs, exchange, feed::{self, tz_name}, jobs, ui, window};
use crate::{Gui, addresses::strings, windows::Frame};
use jiff::{Timestamp, civil::{Date, DateTime, Time}};
use slint::{Color, ComponentHandle, Global, Model, ModelRc, VecModel};
use std::{cell::{Cell, RefCell}, collections::HashSet, rc::{Rc, Weak}};
use thurn_app::{events::{layout::last_day, save::{self, Guests, Scope}, text::{ALERTS, hm, identities, meeting_notice, pattern_description, response_address, selected_repeat}}, jobs::Serial, runtime};
use thurn_mail::{compose::{Addr, content_type_for, parse_addrs}, send::block_on};
use thurn_pim::{calendar::{self as cal, Alert, Calendar, Edit, Object, Occurrence, Repeat, TaskListId, Tz, input::typed_time}, graph_calendar::{self, EventAttachment}, invite::{self, Person}};
use thurn_render::links::inspect;

crate::screen!(crate::ui::calendar => EventEditor);

pub type After = Option<Box<dyn FnOnce(&Rc<Gui>)>>;
type NewFile = (String, String, Vec<u8>);

/// Larger files are left out before they reach a calendar server.
const FILE_LIMIT: usize = 5 << 20;

#[derive(Default)]
pub struct State {
    form: RefCell<Option<Rc<Form>>>,
    pub jobs: Serial<Gui>,
    pub activity: RefCell<Option<Rc<super::activity::Activity>>>,
    pub watch: RefCell<Option<thurn_mail::sync::CalendarWatch>>,
}

enum Host {
    Calendar(ui::CalendarWindow),
    Standalone(ui::EventEditor),
}

impl Host {
    fn data(&self) -> ui::EventData<'_> {
        match self {
            Self::Calendar(w) => w.global(),
            Self::Standalone(w) => w.global(),
        }
    }
}

pub struct Form {
    host: Host,
    pub frame: Rc<Frame>,
    gui: Weak<Gui>,
    pub existing: Option<(Object, Occurrence)>,
    read_only: bool,
    invited_me: bool,
    had_people: bool,
    identities: Vec<(String, Addr)>,
    /// Rows of the calendar choice. None is the blank row while nothing is chosen.
    calendars: RefCell<Vec<Option<(i64, TaskListId)>>>,
    /// Custom repeat rule.
    rule: RefCell<Option<String>>,
    picked_repeat: Cell<i32>,
    /// Pattern and start as opened, and the first start of the series.
    first: (Repeat, DateTime, Option<DateTime>),
    alerts: Vec<Option<i64>>,
    first_alert: Option<i32>,
    old_files: Vec<(String, String)>,
    files: RefCell<Vec<NewFile>>,
    dropped: RefCell<Vec<String>>,
    pub exchange: RefCell<Vec<EventAttachment>>,
    /// Hidden imported copies with their titles, and whether each is a series.
    pub copies: Vec<(Object, String, bool)>,
    route: String,
    initial: RefCell<Option<Snapshot>>,
}

type Snapshot = (Result<Edit, String>, Option<(i64, TaskListId)>, String, i32, usize);

pub fn install(gui: &Rc<Gui>) {
    let c = &gui.commands;
    c.add("cal-import", |g, _| { window::show(g); super::files::import(g); });
    c.add("cal-export", |g, _| { window::show(g); super::files::export(g); });
    c.add("calendar-activity", |g, _| super::activity::show(g));
}

pub fn date_of(d: Date) -> ui::Date { ui::Date { year: d.year().into(), month: d.month().into(), day: d.day().into() } }

pub fn picked(d: ui::Date) -> Option<Date> { Date::new(d.year.try_into().ok()?, d.month.try_into().ok()?, d.day.try_into().ok()?).ok() }

pub fn hex(c: Color) -> String { format!("#{:02x}{:02x}{:02x}", c.red(), c.green(), c.blue()) }

fn quarters() -> impl Iterator<Item = Time> { (0..96).map(|q| Time::constant(q / 4, q % 4 * 15, 0, 0)) }

fn zone_names(text: &str) -> ModelRc<slint::SharedString> {
    let text = text.to_lowercase();
    strings(std::iter::once("Local").chain(cal::zone_names()).filter(|z| z.to_lowercase().contains(&text)).map(str::to_owned))
}

/// Connect the date, time, zone and colour fields of a window.
pub fn fields<T: ComponentHandle + 'static>(window: &T) where for<'a> ui::Fields<'a>: Global<'a, T> {
    let f = window.global::<ui::Fields>();
    f.set_times(strings(quarters().map(|t| t.strftime(hm()).to_string())));
    f.set_zones(zone_names(""));
    f.on_day(|d| picked(d).map(|d| d.strftime("%a %-d %b %Y").to_string()).unwrap_or_default().into());
    f.on_clock(|text| typed_time(&text).map_or(text, |t| t.strftime(hm()).to_string().into()));
    f.on_quarter(|text| typed_time(&text).map_or(0, |t| quarters().take_while(|q| *q <= t).count() as i32 - 1));
    f.on_hex(|c| hex(c).into());
    f.on_parse_color(|text, old| {
        let code = text.trim().trim_start_matches('#');
        if code.len() == 6 && code.bytes().all(|b| b.is_ascii_hexdigit()) { feed::parse_colour(&format!("#{code}")) } else { old }
    });
    let w = window.as_weak();
    f.on_find_zones(move |text| if let Some(w) = w.upgrade() { w.global::<ui::Fields>().set_zones(zone_names(&text)); });
    let w = window.as_weak();
    f.on_zone_row(move |zone| w.upgrade().and_then(|w| w.global::<ui::Fields>().get_zones().iter().position(|z| z == zone)).unwrap_or(0) as i32);
}

pub fn current(g: &Gui) -> Option<Rc<Form>> { g.calendar.events.form.borrow().clone() }

pub fn calendar_closed(g: &Gui) {
    if current(g).is_some_and(|f| f.attached()) { g.calendar.events.form.take(); }
}

pub fn has_edits(g: &Gui) -> bool { current(g).is_some_and(|f| f.data().get_busy() || f.changed()) }

/// Close the editor, after a question about unsaved changes, then go on.
pub fn leave(g: &Gui, next: impl FnOnce(&Rc<Gui>) + 'static) {
    let g = g.rc();
    let Some(form) = current(&g) else { return next(&g) };
    if form.data().get_busy() { return form.say("Wait for the calendar change to finish."); }
    if form.frame.blocked() { return form.frame.ask_close(); }
    if !form.changed() {
        form.close();
        return next(&g);
    }
    runtime::spawn(async move {
        let save = g.unsaved(&form.frame, "this event").await;
        if !form.is_open() { return; }
        match save {
            Some(true) => form.save(Some(Box::new(next))).await,
            Some(false) => {
                form.close();
                next(&g);
            }
            None => {}
        }
    });
}

/// Calendars were read again. An untouched editor follows them.
pub fn calendars_changed(g: &Gui) {
    let Some(form) = current(g).filter(|f| !f.data().get_busy() && !f.changed()) else { return };
    let cals = g.calendar.cals.borrow().clone();
    let gone = form.existing.as_ref().is_some_and(|(o, _)| !cals.iter().any(|c| c.id == o.calendar));
    if !gone { form.fill_calendars(g, &cals, form.selected().map(|(id, _)| id)); }
    if gone || form.calendars.borrow().iter().all(Option::is_none) { return form.close(); }
    form.remember();
}

pub fn new_event(g: &Gui, start: DateTime, end: DateTime, all_day: bool) {
    if !g.calendar.cals.borrow().iter().any(|c| c.can_add() && c.has_events()) {
        return g.alert_in(g.calendar.frame.borrow().as_ref(), "No calendar to add to",
            "Choose + Calendar and select On this computer, or enable a calendar account.");
    }
    show(g, None, -1, Edit {
        all_day, start, end, repeat: Repeat::Never, tz: tz_name(g),
        alert: feed::prefs(g).default_alert.map_or(Alert::None, Alert::Before),
        busy: Some(true), private: Some(false), url: Some(String::new()), ..Default::default()
    });
}

pub fn open(g: &Gui, o: &Occurrence, id: i32) {
    let Some(object) = g.calendar.objects.borrow().iter().find(|x| x.calendar == o.calendar && x.url == o.url).cloned() else { return };
    // The event's own local time, next to its zone.
    let zone = o.tzid.as_deref().map_or(g.calendar.tz.get(), cal::zone);
    let (start, end) = (o.start.in_zone(zone), o.end.in_zone(zone));
    let edit = Edit {
        summary: o.summary.clone(),
        location: o.location.clone(),
        description: o.description.clone(),
        all_day: o.all_day,
        start: start.datetime(),
        end: if o.all_day { last_day(end).to_datetime(Time::MIN) } else { end.datetime() },
        repeat: if o.recurring && o.rrule.is_none() { Repeat::Keep } else { Repeat::of(o.rrule.as_deref()) },
        tz: o.tzid.clone().or_else(|| tz_name(g)),
        alert: o.alert.map_or(Alert::None, Alert::Before),
        url: Some(o.link.clone()),
        busy: Some(o.busy),
        private: Some(o.private),
        ..Default::default()
    };
    show(g, Some((object, o.clone())), id, edit);
}

/// Who was asked, for one event.
struct Meeting {
    organizer: Option<Person>,
    attendees: Vec<Person>,
    cancelled: bool,
    /// Your identity on the series, and the one another time is proposed from.
    mine: Option<(String, Addr)>,
    other: Option<(String, Addr)>,
}

fn meeting(g: &Gui, existing: Option<&(Object, Occurrence)>) -> Meeting {
    let master = existing.and_then(|(o, occ)| o.ical.children_named("VEVENT").find(|v| v.text("UID") == occ.uid && v.get("RECURRENCE-ID").is_none()));
    // A changed occurrence can have answers of its own.
    let once = existing.and_then(|(o, occ)| {
        let at = occ.instance?;
        o.ical.children_named("VEVENT").find(|v| v.text("UID") == occ.uid && v.get("RECURRENCE-ID").and_then(cal::when_of) == Some(at))
    });
    let (organizer, mut attendees) = once.or(master).map(invite::people).unwrap_or_default();
    if attendees.is_empty() && once.is_some() && let Some(m) = master { attendees = invite::people(m).1; }
    let cfg = g.cfg();
    let account = existing.and_then(|(o, _)| feed::calendar(g, o.calendar)).map(|c| c.account).unwrap_or_default();
    Meeting {
        organizer: organizer.or_else(|| master.and_then(|m| invite::people(m).0)),
        attendees,
        cancelled: once.iter().chain(master.iter()).any(|e| e.text("STATUS").eq_ignore_ascii_case("CANCELLED")),
        mine: master.and_then(|v| invite::attendee_identity(&cfg, v, &account)),
        other: master.and_then(|v| invite::identity_of(&cfg, v)),
    }
}

/// Without `existing` the editor creates an event.
fn show(g: &Gui, existing: Option<(Object, Occurrence)>, id: i32, e: Edit) {
    if current(g).is_some() { return leave(g, move |g| show(g, existing, id, e)); }
    let parent = g.calendar.frame.borrow().clone();
    let target = existing.as_ref().map_or(-1, |(_, o)| super::popover::target(g, o, id));
    let (host, frame) = if target >= 0 && let (Some(calendar), Some(frame)) = (window::screen(g), parent.as_ref()) {
        fields(&calendar);
        (Host::Calendar(calendar), frame.clone())
    } else {
        let window = match ui::EventEditor::new() {
            Ok(window) => window,
            Err(e) => return log::error!("cannot open the event editor: {e}"),
        };
        fields(&window);
        crate::addresses!(crate::ui::calendar, g, &window);
        let frame = g.adopt(&window, parent.as_ref(), false);
        (Host::Standalone(window), frame)
    };
    let calendar = existing.as_ref().and_then(|(_, o)| feed::calendar(g, o.calendar));
    let read_only = existing.is_some() && calendar.as_ref().is_none_or(|c| !c.can_update());
    let cfg = g.cfg();
    let people = meeting(g, existing.as_ref());
    let invited_me = people.organizer.as_ref().is_some_and(|o| !cfg.accounts.iter().any(|a| a.is_me(&o.email)));
    let identities = identities(&cfg);
    let mut alerts: Vec<(String, Option<i64>)> = ALERTS.iter().map(|(l, m)| (l.to_string(), *m)).collect();
    let alert = if let Alert::Before(m) = e.alert { Some(m) } else { None };
    if let Some(m) = alert && !alerts.iter().any(|(_, x)| *x == alert) { alerts.push((format!("{m} minutes before"), Some(m))); }
    let alert_row = alerts.iter().position(|(_, m)| *m == alert).unwrap_or(0) as i32;
    let series_start = existing.as_ref().and_then(|(o, occ)| {
        let master = o.ical.master(Some(&occ.uid))?;
        let stamp = Timestamp::from_second(cal::when_of(master.get("DTSTART")?)?).ok()?;
        let zone = if occ.all_day { Tz::UTC } else { occ.tzid.as_deref().map_or(Tz::LOCAL, cal::zone) };
        Some(zone.display(stamp).datetime())
    });
    let repeat = match &e.repeat {
        Repeat::Never => 0,
        Repeat::Daily => 1,
        Repeat::Weekly => 2,
        Repeat::Monthly => 3,
        Repeat::Yearly => 4,
        Repeat::Keep | Repeat::Custom(_) => 5,
    };

    let w = host.data();
    // A calendar keeps its globals between events. Clear optional and asynchronous
    // fields before filling the next event, even if the previous form was discarded.
    w.set_status(Default::default());
    w.set_busy(false);
    w.set_overwrite(false);
    w.set_reply_comment(Default::default());
    w.set_reply_notify(true);
    w.set_reply(Default::default());
    w.set_show_guests(false);
    w.set_guests(Default::default());
    w.set_guest_status(Default::default());
    w.set_identity(0);
    w.set_copies(Default::default());
    w.set_exchange_rows(Default::default());
    w.set_exchange_loadable(false);
    w.set_exchange_loaded(false);
    w.set_exchange_loading(false);
    w.set_is_new(existing.is_none());
    w.set_read_only(read_only);
    w.set_summary((&e.summary).into());
    w.set_location((&e.location).into());
    w.set_all_day(e.all_day);
    w.set_start_date(date_of(e.start.date()));
    w.set_start_time(e.start.strftime(hm()).to_string().into());
    w.set_end_date(date_of(e.end.date()));
    w.set_end_time(e.end.strftime(hm()).to_string().into());
    let zone = e.tz.as_deref().map(|z| cal::zone(z).name().to_owned()).filter(|z| cal::zone_names().iter().any(|n| n == z));
    w.set_zone(zone.unwrap_or_else(|| "Local".into()).into());
    w.set_repeat(repeat);
    w.set_alerts(strings(alerts.iter().map(|(l, _)| l.clone())));
    w.set_alert(alert_row);
    w.set_show_as((e.busy == Some(false)).into());
    w.set_private(e.private == Some(true));
    w.set_url(e.url.as_deref().unwrap_or_default().into());
    w.set_description((&e.description).into());
    w.set_notes_first(!e.description.is_empty());
    w.set_can_overwrite(!read_only && calendar.as_ref().is_some_and(graph_calendar::is_graph));
    w.set_can_delete(calendar.as_ref().is_some_and(Calendar::can_remove));
    w.set_identities(strings(identities.iter().map(|(a, x)| format!("{x} ({})", g.account_label(a)))));
    if let Some((_, o)) = &existing { links(&w, o); }
    let old_files = existing.as_ref().map(|(_, o)| o.attachments.clone()).unwrap_or_default();
    w.set_more(!old_files.is_empty() || e.url.as_deref().is_some_and(|u| !u.is_empty()) || w.get_private() || w.get_show_as() == 1);
    let invited = invited_me && existing.is_some();
    w.set_invited(invited);
    let mut route = String::new();
    if let (true, Some((o, _)), Some(c), Some(organizer)) = (invited, &existing, &calendar, &people.organizer) {
        let graph = graph_calendar::is_graph(c) && graph_calendar::exchange_meeting(o);
        let status = people.mine.as_ref().and_then(|(_, m)| people.attendees.iter().find(|p| p.email.eq_ignore_ascii_case(&m.email)))
            .map_or("no answer yet", Person::status);
        w.set_reply(ui::Reply {
            context: format!("Organizer · {}\nReply as · {}\nYour answer · {status}", organizer.addr(), response_address(&cfg, c, graph, people.mine.as_ref())).into(),
            refusal: if !c.can_edit() && c.details.rights.rsvp != Some(true) { "You don’t have permission to respond." }
                else if people.cancelled { "Cancelled by the organizer. No reply is needed." } else { "" }.into(),
            enabled: people.mine.is_some() || graph,
            graph,
            can_propose: graph || people.other.is_some(),
        });
        route = format!("From {}\nOrganizer · {}", response_address(&cfg, c, graph, people.other.as_ref()), organizer.addr());
    }
    let mut notes = vec![];
    if read_only { notes.push("This calendar is read-only."); }
    if !invited_me && existing.as_ref().is_some_and(|(_, o)| o.meeting) { notes.push("Saving asks before sending anything to the invitees."); }
    w.set_note(notes.join("\n").into());

    let form = Rc::new(Form {
        gui: g.weak(), frame: frame.clone(), read_only, invited_me, had_people: !people.attendees.is_empty(), identities,
        calendars: Default::default(),
        rule: RefCell::new(if let Repeat::Custom(r) = &e.repeat { Some(r.clone()) } else { None }),
        picked_repeat: Cell::new(repeat),
        first: (e.repeat.clone(), e.start, series_start),
        alerts: alerts.into_iter().map(|(_, m)| m).collect(),
        first_alert: existing.as_ref().map(|_| alert_row),
        old_files, files: Default::default(), dropped: Default::default(), exchange: Default::default(),
        copies: existing.as_ref().map(|(o, _)| exchange::copies(g, &w, o)).unwrap_or_default(),
        route, initial: Default::default(), existing, host,
    });
    form.pick_calendar(g);
    if !invited { form.fill_guests(g, &people); }
    exchange::fill(g, &form);
    form.show_files();
    form.preview();
    form.bind();
    form.remember();
    g.calendar.events.form.replace(Some(form.clone()));
    match &form.host {
        Host::Calendar(calendar) => {
            calendar.global::<ui::Cal>().set_editing(target);
            form.data().set_attached(true);
        }
        Host::Standalone(window) => {
            let weak = g.weak();
            *frame.may_close.borrow_mut() = Some(Rc::new(move || {
                if let Some(g) = weak.upgrade() { leave(&g, |_| {}); }
                false
            }));
            let weak = g.weak();
            frame.on_closed(move || if let Some(g) = weak.upgrade() { g.calendar.events.form.take(); });
            frame.present();
            if form.data().get_is_new() { window.invoke_focus_title(); }
        }
    }
}

fn links(w: &ui::EventData<'_>, o: &Occurrence) {
    let (mut seen, mut join, mut more) = (HashSet::new(), None, vec![]);
    let link = |label: &str, url: &str| ui::EventLink { label: label.into(), url: url.into() };
    for uri in &o.conference_links {
        if !seen.insert(inspect(0, "", uri).target) { continue; }
        if join.is_none() { join = Some(uri); } else { more.push(link("Alternate meeting link", uri)); }
    }
    for l in &o.body_links {
        if !seen.insert(l.target.clone()) { continue; }
        let text = l.text.trim();
        let label = if text.is_empty() || text.contains("://") { l.host.as_str() } else { text };
        more.push(link(if label.is_empty() { "Link" } else { label }, &l.url));
    }
    w.set_join_link(join.map(String::as_str).unwrap_or_default().into());
    w.set_call_details((&o.call_details).into());
    w.set_links(ModelRc::new(VecModel::from(more)));
}

impl Form {
    pub fn data(&self) -> ui::EventData<'_> { self.host.data() }

    pub fn attached(&self) -> bool { matches!(self.host, Host::Calendar(_)) }

    pub fn is_open(&self) -> bool {
        self.frame.is_open() && self.gui().and_then(|g| current(&g)).is_some_and(|f| std::ptr::eq(f.as_ref(), self))
    }

    pub fn close(&self) {
        if !self.is_open() { return; }
        match &self.host {
            Host::Standalone(_) => self.frame.close(),
            Host::Calendar(w) => {
                if let Some(g) = self.gui() { g.calendar.events.form.take(); }
                w.global::<ui::Addresses>().invoke_hide();
                self.data().set_attached(false);
                let cal = w.global::<ui::Cal>();
                cal.set_editing(-1);
                cal.set_anchor(Default::default());
                window::calendar_zones(w);
                w.invoke_focus_calendar();
            }
        }
    }

    pub fn gui(&self) -> Option<Rc<Gui>> { self.gui.upgrade() }

    pub fn say(&self, text: &str) { self.data().set_status(text.into()); }

    fn bind(self: &Rc<Self>) {
        let w = self.data();
        let me = || Rc::downgrade(self);
        let plain = |run: fn(&Rc<Self>)| {
            let me = me();
            move || if let Some(me) = me.upgrade() { run(&me); }
        };
        w.on_dismiss(plain(|me| if let Some(g) = me.gui() { leave(&g, |_| {}); }));
        w.on_save(plain(|me| {
            let me = me.clone();
            runtime::spawn(async move { me.save(None).await; });
        }));
        w.on_delete(plain(|me| {
            let me = me.clone();
            runtime::spawn(async move { me.delete().await; });
        }));
        w.on_pattern_changed(plain(|me| me.preview()));
        w.on_edit_repeat(plain(Self::edit_repeat));
        w.on_attach(plain(Self::attach));
        w.on_clear_files(plain(|me| {
            me.files.borrow_mut().clear();
            me.dropped.replace(me.old_files.iter().map(|(n, _)| n.clone()).collect());
            me.show_files();
        }));
        w.on_load_files(plain(exchange::load));
        w.on_open_outlook(plain(|me| if let (Some(g), Some((_, o))) = (me.gui(), &me.existing) {
            dialogs::link(&g, &me.frame, "View attachments in Outlook", &o.outlook_url);
        }));
        w.on_propose(plain(|me| me.reply_elsewhere(dialogs::propose)));
        w.on_pass_on(plain(|me| me.reply_elsewhere(dialogs::delegate)));
        let form = me();
        w.on_repeat_picked(move |i| if let Some(me) = form.upgrade() {
            if i == 5 { return me.edit_repeat(); }
            me.picked_repeat.set(i);
            me.preview();
        });
        let form = me();
        w.on_open_link(move |url, label| if let Some(me) = form.upgrade() && let Some(g) = me.gui() { dialogs::link(&g, &me.frame, &label, &url); });
        let form = me();
        w.on_access_file(move |i, save| if let Some(me) = form.upgrade() { exchange::access(&me, i as usize, save); });
        let form = me();
        w.on_remove_copy(move |i| if let Some(me) = form.upgrade() { exchange::remove_copy(&me, i as usize); });
        let form = me();
        w.on_answer(move |i| if let Some(me) = form.upgrade() { runtime::spawn(async move { me.answer(i as usize).await; }); });
    }

    fn reply_elsewhere(&self, ask: fn(&Gui, &Object, &Occurrence, &str, bool)) {
        let (Some(g), Some((o, occ))) = (self.gui(), self.existing.clone()) else { return };
        let (route, graph) = (self.route.clone(), self.data().get_reply().graph);
        leave(&g, move |g| ask(g, &o, &occ, &route, graph));
    }

    fn selected(&self) -> Option<(i64, TaskListId)> {
        self.calendars.borrow().get(usize::try_from(self.data().get_calendar()).ok()?).copied().flatten()
    }

    fn pick_calendar(&self, g: &Gui) {
        let cals = g.calendar.cals.borrow().clone();
        let preferred = self.existing.as_ref().map(|(_, o)| o.calendar).or_else(|| match cal::CollectionKind::Events.destination(&g.cfg(), &cals) {
            Ok(c) => Some(c.id),
            Err(e) => { self.say(&e.to_string()); None }
        });
        self.fill_calendars(g, &cals, preferred);
    }

    fn fill_calendars(&self, g: &Gui, cals: &[Calendar], preferred: Option<i64>) {
        let original = self.existing.as_ref().map(|(_, o)| o.calendar);
        let choices: Vec<_> = cals.iter().filter(|c| Some(c.id) == original || (c.can_add() && c.has_events())).collect();
        let mut ids: Vec<_> = choices.iter().map(|c| Some((c.id, c.task_list_id()))).collect();
        if self.calendars.borrow().iter().filter(|i| i.is_some()).eq(&ids) { return; }
        let previous = self.selected();
        let mut names: Vec<_> = choices.iter().map(|c| if c.is_subscription() { c.name.clone() } else { format!("{} ({})", c.display_label(), g.account_label(&c.account)) }).collect();
        // The same number may belong to another calendar now. Then nothing is chosen.
        let row = ids.iter().position(|i| i.map(|i| i.0) == preferred && (previous.is_none() || previous == *i));
        if row.is_none() && !ids.is_empty() {
            ids.insert(0, None);
            names.insert(0, String::new());
        }
        self.calendars.replace(ids);
        self.data().set_calendars(strings(names));
        self.data().set_calendar(row.unwrap_or(0) as i32);
    }

    fn fill_guests(&self, g: &Gui, people: &Meeting) {
        let w = self.data();
        let organizer = people.organizer.as_ref().map(|o| o.email.as_str()).unwrap_or_default();
        let others: Vec<_> = people.attendees.iter().filter(|p| !p.email.eq_ignore_ascii_case(organizer)).collect();
        w.set_show_guests(!people.attendees.is_empty() || people.organizer.is_some());
        w.set_guests(others.iter().map(|p| p.addr().to_string()).collect::<Vec<_>>().join(", ").into());
        w.set_guest_status(others.iter().map(|p| format!("{}: {}", p.name.as_ref().unwrap_or(&p.email), p.status())).collect::<Vec<_>>().join(" · ").into());
        // The organizer's identity first, then the one of the calendar's account.
        let account = self.selected().and_then(|(id, _)| feed::calendar(g, id)).map(|c| c.account);
        let row = self.identities.iter().position(|(_, x)| x.email.eq_ignore_ascii_case(organizer))
            .or_else(|| self.identities.iter().position(|(a, _)| Some(a) == account.as_ref()));
        w.set_identity(row.unwrap_or(0) as i32);
    }

    fn snapshot(&self) -> Snapshot {
        (self.read(), self.selected(), self.data().get_guests().into(), self.data().get_identity(), self.files.borrow().len())
    }

    fn remember(&self) { self.initial.replace(Some(self.snapshot())); }

    fn changed(&self) -> bool { !self.read_only && self.initial.borrow().as_ref() != Some(&self.snapshot()) }

    fn repeat(&self) -> Repeat { selected_repeat(self.data().get_repeat() as u32, &self.rule.borrow()) }

    fn zone(&self) -> Tz { cal::zone(&self.data().get_zone()) }

    fn read(&self) -> Result<Edit, String> {
        let w = self.data();
        let all_day = w.get_all_day();
        let at = |date: ui::Date, time: slint::SharedString| {
            let time = if all_day { Time::MIN } else {
                typed_time(&time).ok_or_else(|| format!("{time}: give a time like {}", Time::constant(14, 30, 0, 0).strftime(hm())))?
            };
            picked(date).map(|d| d.to_datetime(time)).ok_or_else(|| "bad date".to_owned())
        };
        let start = at(w.get_start_date(), w.get_start_time())?;
        let end = at(w.get_end_date(), w.get_end_time())?;
        if end < start { return Err("it ends before it starts".into()); }
        let summary = w.get_summary().trim().to_owned();
        Ok(Edit {
            summary: if summary.is_empty() { "New Event".into() } else { summary },
            location: w.get_location().trim().into(),
            description: w.get_description().into(),
            all_day, start, end,
            repeat: self.repeat(),
            tz: Some(w.get_zone().into()),
            alert: if self.first_alert == Some(w.get_alert()) { Alert::Keep }
                else { self.alerts.get(w.get_alert() as usize).copied().flatten().map_or(Alert::None, Alert::Before) },
            url: Some(w.get_url().trim().into()),
            busy: Some(w.get_show_as() == 0),
            private: Some(w.get_private()),
            attach: vec![],
            detach: self.dropped.borrow().clone(),
        })
    }

    /// Next dates of the repeat pattern.
    fn preview(&self) {
        let w = self.data();
        let pattern = self.repeat();
        if pattern == Repeat::Never { return w.set_repeat_note("".into()); }
        let Some(rule) = pattern.rule() else { return w.set_repeat_note("Uses the existing series dates.".into()) };
        let all_day = w.get_all_day();
        let zone = if all_day { Tz::UTC } else { self.zone() };
        let dates = picked(w.get_start_date()).and_then(|date| {
            let from = date.to_datetime(if all_day { Time::MIN } else { typed_time(&w.get_start_time())? });
            let (old, start, series) = &self.first;
            let first = if *old == pattern && *start == from { series.unwrap_or(from) } else { from };
            cal::preview_rule(&rule, first, from, zone)
        });
        let format = if all_day { "%-d %b %Y".to_owned() } else { format!("%-d %b %Y {}", hm()) };
        let dates = match dates {
            Some(v) if !v.is_empty() => v.iter().map(|d| d.strftime(&format).to_string()).collect::<Vec<_>>().join(" · "),
            Some(_) => "No dates in the next 20 years".into(),
            None => "Preview unavailable".into(),
        };
        w.set_repeat_note(format!("{} · {}\nPattern from this date · {dates}", pattern_description(&rule, zone), if all_day { "All day" } else { zone.name() }).into());
    }

    fn edit_repeat(self: &Rc<Self>) {
        let me = self.clone();
        runtime::spawn(async move {
            let Some(g) = me.gui() else { return };
            let start = picked(me.data().get_start_date()).unwrap_or_else(|| feed::today(&g));
            let zone = (!me.data().get_all_day()).then(|| me.zone());
            let current = me.rule.borrow().clone();
            match dialogs::repeat(&g, &me.frame, start, zone, current.as_deref()).await {
                Some(rule) => {
                    me.rule.replace(Some(rule));
                    me.picked_repeat.set(5);
                    me.preview();
                }
                None => me.data().set_repeat(me.picked_repeat.get()),
            }
        });
    }

    fn show_files(&self) {
        let dropped = self.dropped.borrow();
        let names: Vec<_> = self.old_files.iter().map(|(n, _)| n).filter(|n| !dropped.contains(n)).cloned()
            .chain(self.files.borrow().iter().map(|(n, _, _)| n.clone())).collect();
        let links: Vec<_> = self.old_files.iter().filter(|(_, u)| u != "inline").map(|(n, u)| format!("{n}: {u}")).collect();
        self.data().set_files(if names.is_empty() { "None".into() } else { names.join(", ").into() });
        self.data().set_files_tip(if links.is_empty() { names.join("\n") } else { links.join("\n") }.into());
    }

    fn attach(self: &Rc<Self>) {
        let me = self.clone();
        runtime::spawn(async move {
            let Some(g) = me.gui() else { return };
            for path in g.pick_files(Some(&me.frame), "Attach to the Event", &[]).await {
                let Ok(data) = std::fs::read(&path) else { continue };
                if data.len() > FILE_LIMIT { continue; }
                let name = path.file_name().map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned());
                let kind = content_type_for(&name).to_owned();
                me.files.borrow_mut().push((name, kind, data));
            }
            if me.is_open() { me.show_files(); }
        });
    }

    /// Job that disables the editor while it runs and closes it when it worked.
    pub fn run(self: &Rc<Self>, what: &str, after: After, job: impl FnOnce() -> Result<String, String> + Send + 'static) {
        let Some(g) = self.gui().filter(|_| self.is_open() && !self.data().get_busy()) else { return };
        self.say("");
        self.data().set_busy(true);
        jobs::start(&g, what, jobs::Plan { form: Some(self.clone()), after, config: false }, job);
    }

    /// Save the event, then guests and invitations.
    async fn save(self: Rc<Self>, after: After) {
        let Some(g) = self.gui().filter(|_| !self.read_only && !self.data().get_busy()) else { return };
        let (w, frame) = (self.data(), Some(&self.frame));
        self.say("");
        let mut edit = match self.read() {
            Ok(edit) => edit,
            Err(e) => return g.alert_in(frame, "Not saved", &e),
        };
        edit.attach = self.files.borrow().clone();
        let typed = w.get_guests();
        let mut guests: Option<Guests> = None;
        if !self.invited_me {
            let list = parse_addrs(typed.trim());
            if !typed.trim().is_empty() && (list.is_empty() || list.iter().any(|a| !a.email.contains('@'))) {
                w.set_guest_focus(w.get_guest_focus() + 1);
                return self.say("Enter a valid email address for each guest.");
            }
            if !list.is_empty() || self.had_people {
                guests = self.identities.get(w.get_identity() as usize).map(|(a, from)| (a.clone(), from.clone(), list));
            }
        }
        let (guests_changed, repeat_changed) = match &*self.initial.borrow() {
            Some((old, _, to, from, _)) => (*to != typed.as_str() || *from != w.get_identity(), old.as_ref().is_ok_and(|o| o.repeat != edit.repeat)),
            None => (false, false),
        };
        let chosen = self.selected();
        let mut scope = Scope::Series;
        if let Some((o, occ)) = self.existing.as_ref().filter(|(_, o)| o.recurring) {
            let Some(calendar) = feed::calendar(&g, o.calendar) else { return self.say("Calendar unavailable.") };
            let mut detail = meeting_notice(o, occ, &calendar);
            let (scopes, note) = save::scopes(chosen.map(|c| c.0) != Some(o.calendar) || guests_changed, repeat_changed, guests.is_some());
            if let Some(note) = note { detail.push('\n'); detail.push_str(note); }
            let Some(answer) = dialogs::scope(&g, frame, &occ.summary, &detail, scopes).await else { return };
            scope = answer;
        }
        // The list may have been read again while a question was open.
        let find = |g: &Gui| chosen.and_then(|(id, key)| feed::calendar(g, id).filter(|c| c.task_list_id() == key));
        let mut send = false;
        if let Some((_, from, list)) = guests.as_ref().filter(|(_, _, l)| scope == Scope::Series && !l.is_empty()) {
            let to = list.iter().map(|a| a.email.as_str()).collect::<Vec<_>>().join(", ");
            let source = find(&g).filter(graph_calendar::is_graph).map_or_else(|| from.email.clone(), |c| format!("Microsoft 365 ({})", g.account_label(&c.account)));
            let detail = format!("From {source}\nTo {to}\nSave Only skips the invitation email. Your provider may send meeting updates.");
            match g.choose(frame, "Send invitations?", &detail, &["Cancel", "Save Only", "Save and Send"], None).await {
                1 => {}
                2 => send = true,
                _ => return,
            }
        }
        if !guests_changed && !send { guests = None; }

        let chosen = find(&g);
        let source = match &self.existing {
            Some((o, _)) => feed::calendar(&g, o.calendar),
            None => chosen.clone(),
        };
        let (Some(source), Some(chosen)) = (source, chosen) else {
            return self.say("Calendar unavailable. Choose an available calendar before saving.");
        };
        let cfg = g.cfg();
        let target = |calendar: &Calendar| cfg.pim_account(&calendar.account).ok()
            .map(|account| save::Target { cfg: cfg.as_ref().clone(), paths: g.paths.clone(), account, calendar: calendar.clone() });
        let Some(from) = target(&source) else { return self.say("Calendar account unavailable.") };
        let Some((mut o, occ)) = self.existing.clone() else {
            return self.run("Saving", after, move || from.create(&edit, &guests, send));
        };
        o.graph.overwrite = w.get_overwrite();
        if chosen.id == source.id {
            return self.run("Saving", after, move || from.update(&o, &occ, edit, scope, &guests, send));
        }
        // A move takes the whole series.
        let Some(to) = target(&chosen) else { return self.say("Calendar account unavailable.") };
        if occ.recurring { cal::anchor_series_edit(&o, &occ, &mut edit); }
        let exchange = graph_calendar::is_graph(&source);
        o.graph.overwrite = exchange;
        if exchange || occ.meeting && graph_calendar::is_graph(&chosen) {
            let detail = if exchange {
                "Exchange may delete newer changes to the original. The copy will no longer receive updates from the organizer."
            } else {
                "The meeting will be copied and the original deleted. The copy will no longer receive updates from the organizer."
            };
            if g.choose(frame, "Move this event?", detail, &["Cancel", "Move Anyway"], None).await != 1 { return; }
        }
        self.run("Moving", after, move || from.move_to(&to, &o, &occ.uid, &edit, &guests, send));
    }

    async fn delete(self: Rc<Self>) {
        let (Some(g), Some((mut o, occ))) = (self.gui(), self.existing.clone()) else { return };
        let Some(calendar) = feed::calendar(&g, o.calendar) else { return };
        let cfg = g.cfg();
        let Ok(account) = cfg.pim_account(&calendar.account) else { return };
        let exchange = graph_calendar::is_graph(&calendar);
        let notify = !self.invited_me && self.had_people && !occ.recurring;
        let buttons: &[&str] = if occ.recurring { &["Cancel", "This Occurrence", "This and Following", "Entire Series"] }
            else if notify { &["Cancel", "Delete Only", "Delete and Notify"] }
            else { &["Cancel", "Delete"] };
        let mut detail = meeting_notice(&o, &occ, &calendar);
        detail.push_str(if calendar.is_local() { "\nRemoved on this computer." } else { "\nRemoved from this calendar on all synced devices." });
        if self.invited_me { detail.push_str("\nThis removes your copy. Use Decline to answer the organizer."); }
        else if notify { detail.push_str("\nDelete and Notify sends a cancellation to the guests."); }
        if exchange { detail.push_str("\nExchange may also delete newer changes."); }
        let title = format!("{} {}?", if self.invited_me { "Remove your copy of" } else { "Delete" }, occ.summary);
        let answer = g.choose(Some(&self.frame), &title, &detail, buttons, None).await;
        if answer == 0 { return; }
        o.graph.overwrite = exchange;
        let paths = g.paths.clone();
        self.run("Deleting", None, move || {
            let name = &occ.summary;
            if answer == 2 && occ.recurring {
                return block_on(cal::end_series(&account, &paths, &calendar, &o, &occ)).map(|_| format!("Deleted {name} from this time on")).map_err(|e| format!("{e:#}"));
            }
            if answer == 2 {
                block_on(invite::send_invitations(&cfg, &paths, &calendar, &o, &o.ical, &occ.uid, "CANCEL")).map_err(|e| format!("Not deleted: {e:#}"))?;
                if exchange { return Ok(format!("Canceled {name}")); }
            }
            if answer == 1 && occ.recurring { block_on(cal::delete_one(&account, &paths, &calendar, &o, &occ)) }
            else { block_on(cal::delete(&account, &paths, &calendar, &o)) }
                .map(|_| format!("Deleted {name}")).map_err(|e| format!("{e:#}"))
        });
    }

    /// Reply to the organizer: accept, maybe or decline.
    async fn answer(self: Rc<Self>, i: usize) {
        let (label, status) = [("Accept", "ACCEPTED"), ("Maybe", "TENTATIVE"), ("Decline", "DECLINED")][i];
        let (Some(g), Some((o, occ))) = (self.gui(), self.existing.clone()) else { return };
        let Some(c) = feed::calendar(&g, o.calendar) else { return };
        if has_edits(&g) { return self.say("Save or discard your event changes before answering."); }
        let text: Option<String> = self.data().get_reply_notify().then(|| self.data().get_reply_comment().into());
        let (cfg, paths) = (g.cfg(), g.paths.clone());
        if let (Some(instance), true) = (occ.instance, occ.recurring) {
            let detail = format!("{}\n{label} · {} · {}", self.data().get_reply().context, occ.start.strftime("%a %-d %b %Y"),
                if text.is_some() { "Email the organizer" } else { "No response email" });
            match g.choose(Some(&self.frame), &format!("{} repeats.", occ.summary), &detail, &["Cancel", "This Occurrence", "Entire Series"], None).await {
                0 => return,
                1 => return self.run("Answering", None, move || block_on(invite::respond_one(&cfg, &paths, &o, &c, &occ.uid, instance, occ.end - occ.start, status, text.as_deref())).map_err(|e| format!("{e:#}"))),
                _ => {}
            }
        }
        self.run("Answering", None, move || block_on(invite::respond(&cfg, &paths, &o, &c, status, text.as_deref())).map_err(|e| format!("{e:#}")));
    }
}
