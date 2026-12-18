//! Terminal calendar with an agenda, month view and event editor.

use jiff::{SignedDuration, ToSpan, civil::{Date, DateTime, Time}};
use thurn_core::calendar::CalendarTime;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use std::collections::VecDeque;
use std::sync::mpsc;
use thurn_core::Paths;
use thurn_core::calendar::{self as cal, Alert, Calendar, Edit, Object, Occurrence, Repeat, Tz};
use thurn_core::config::Config;
use thurn_core::invite;
use thurn_core::send::block_on;
use thurn_core::store::Store;

pub enum Outcome {
    Stay,
    Close,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Agenda,
    Month,
}

struct Form {
    /// The occurrence selected when the editor opened.
    editing: Option<(Occurrence, Object)>,
    fields: [String; 5],
    /// Snapshot used to distinguish edited fields from untouched values.
    orig: [String; 5],
    all_day: bool,
    cal: usize,
    /// 0..5 the fields, 5 all day, 6 calendar
    at: usize,
    /// Typing replaces the value immediately after focus enters the field.
    fresh: bool,
}

const LABELS: [&str; 5] = ["Title", "Date", "Starts", "Ends", "Where"];

enum Ask {
    /// x: delete (a repeating event: one time or all)
    Delete(Box<Occurrence>),
    /// a / m / D: answer an invitation (mails the organizer)
    Answer(Box<Occurrence>, &'static str),
    /// saving changes to one time of a repeating event: o / f / a
    Save(Box<(Occurrence, Object, Calendar, Edit)>),
}

struct Tasks {
    sel: usize,
    top: usize,
    adding: Option<String>,
}

type Work = Box<dyn FnOnce(Config, Paths) -> anyhow::Result<String> + Send>;

/// Run screen actions in submission order and retain each result until the reader collects it.
pub struct Jobs {
    cfg: Config,
    paths: Paths,
    queue: VecDeque<Work>,
    running: Option<mpsc::Receiver<Result<String, String>>>,
}

impl Jobs {
    pub fn new(cfg: &Config, paths: &Paths) -> Self {
        Jobs { cfg: cfg.clone(), paths: paths.clone(), queue: VecDeque::new(), running: None }
    }

    pub fn config(&self) -> &Config { &self.cfg }

    /// Associate status text with the queued action.
    pub fn run(&mut self, what: &str, f: impl FnOnce(Config, Paths) -> anyhow::Result<String> + Send + 'static) -> String {
        let after = self.busy();
        self.queue.push_back(Box::new(f));
        self.next();
        if after { format!("{what}… (after the one running)") } else { format!("{what}…") }
    }

    fn next(&mut self) {
        if self.running.is_some() {
            return;
        }
        let Some(f) = self.queue.pop_front() else { return };
        let (cfg, paths) = (self.cfg.clone(), self.paths.clone());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f(cfg, paths).map_err(|e| format!("{e:#}")));
        });
        self.running = Some(rx);
    }

    pub fn busy(&self) -> bool {
        self.running.is_some() || !self.queue.is_empty()
    }

    /// Return one status update for completed work and indicate whether any action failed.
    pub fn poll(&mut self) -> Option<(String, bool)> {
        let mut done: Vec<Result<String, String>> = vec![];
        while let Some(rx) = &self.running {
            let r = match rx.try_recv() {
                Ok(r) => r,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => Err("a background action stopped without a result".into()),
            };
            done.push(r);
            self.running = None;
            self.next();
        }
        if done.is_empty() {
            return None;
        }
        let error = done.iter().any(|r| r.is_err());
        Some((done.into_iter().map(|r| r.unwrap_or_else(|e| e)).collect::<Vec<_>>().join("  ·  "), error))
    }
}

/// Continue after per-account failures and report changes alongside named errors.
pub fn sync_each<T>(items: impl IntoIterator<Item = T>, name: impl Fn(&T) -> String, mut sync: impl FnMut(&T) -> anyhow::Result<thurn_core::SyncOutcome>) -> (thurn_core::SyncOutcome, Vec<String>) {
    let (mut n, mut failed) = (thurn_core::SyncOutcome::default(), vec![]);
    for it in items {
        match sync(&it) {
            Ok(k) => { n.changes += k.changes; n.pending_pages += k.pending_pages; }
            Err(e) => failed.push(format!("{}: {e:#}", name(&it))),
        }
    }
    (n, failed)
}

/// The status line after syncing: the changes, or every failure.
pub fn sync_result(what: &str, n: thurn_core::SyncOutcome, failed: Vec<String>) -> anyhow::Result<String> {
    if failed.is_empty() {
        Ok(format!("{what} synced ({n})"))
    } else {
        Err(anyhow::anyhow!("{what}: {n}; failed: {}", failed.join("; ")))
    }
}

#[test]
fn paged_sync_reports_progress_without_hiding_real_errors() {
    let run = |fail: bool| sync_each([1, 2, 3], |i| i.to_string(), |i| {
        anyhow::ensure!(!fail || *i != 3, "offline");
        Ok(thurn_core::SyncOutcome { changes: *i, pending_pages: if *i == 1 { 200 } else { 0 } })
    });
    let (outcome, failed) = run(false);
    assert_eq!(sync_result("calendars", outcome, failed).unwrap(), "calendars synced (6 changes, continuing at next sync)");
    let (outcome, failed) = run(true);
    let error = sync_result("contacts", outcome, failed).unwrap_err().to_string();
    assert!(error.contains("3 changes") && error.contains("3: offline"));
}

pub struct CalendarView {
    cfg: Config,
    paths: Paths,
    cals: Vec<Calendar>,
    objs: Vec<Object>,
    mode: Mode,
    /// Agenda views track the first visible date. Month views track the selected date.
    anchor: Date,
    occ: Vec<Occurrence>,
    sel: usize,
    top: usize,
    detail: bool,
    form: Option<Form>,
    saving: bool,
    ask: Option<Ask>,
    tasks: Option<Tasks>,
    jobs: Jobs,
    /// The days `occ` was filled for.
    loaded: (Date, Date),
    status: String,
    error: bool,
    twelve: bool,
}

const AGENDA_DAYS: i64 = 21;

fn today() -> Date {
    Tz::LOCAL.now().date()
}

/// The six weeks the month view shows for `day`'s month: from the start of
/// the week holding the 1st.
fn month_grid(day: Date, monday_first: bool) -> (Date, Date) {
    let first = day.first_of_month();
    let shift = if monday_first { first.weekday().to_monday_zero_offset() } else { first.weekday().to_sunday_zero_offset() };
    let start = first - (shift as i64).days();
    (start, start + 42.days())
}

/// Convert displayed local times back to the event zone. Preserve untouched wall-clock fields and
/// duration. Editing the end time retains its original day offset.
fn timed_span(was: Option<(CalendarTime, CalendarTime)>, ez: Tz, day: Date, s: Time, e: Time, moved: bool, end_changed: bool) -> Option<(DateTime, DateTime)> {
    let local = |d: Date, t: Time| cal::at_local(Tz::LOCAL, d.to_datetime(t));
    let (start, end) = match was {
        Some((ws, we)) => {
            let start = if moved { local(day, s)? } else { ws };
            let end = if !end_changed {
                start.checked_add(we - ws)?
            } else {
                let days = we.in_zone(Tz::LOCAL).date() - ws.in_zone(Tz::LOCAL).date();
                let first = start.in_zone(Tz::LOCAL).date();
                let end = local(first.checked_add(days).ok()?, e)?;
                if end < start { local(first.tomorrow().ok()?, e)?.max(start) } else { end }
            };
            (start, end)
        }
        None => (local(day, s)?, local(if e <= s { day.tomorrow().ok()? } else { day }, e)?),
    };
    Some((start.in_zone(ez).datetime(), end.in_zone(ez).datetime()))
}

/// Scroll only far enough to bring the selected row into view.
fn scroll_top(top: usize, sel: usize, h: usize) -> usize {
    let h = h.max(1);
    if sel < top {
        sel
    } else if sel >= top + h {
        sel + 1 - h
    } else {
        top
    }
}

/// A typed date: 2026-12-14, today, tomorrow.
fn parse_date(s: &str) -> Option<Date> {
    match s.trim().to_ascii_lowercase().as_str() {
        "today" | "" => Some(today()),
        "tomorrow" => Some(today() + 1.day()),
        t => Date::strptime("%Y-%m-%d", t).ok(),
    }
}

/// A typed time: 14:30, 1430, 2:30 pm, 2pm, 14.
fn parse_time(text: &str) -> Option<Time> {
    let t = text.trim().to_ascii_uppercase().replace('.', ":");
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    let t = if !digits.is_empty() && digits.len() <= 2 && !t[digits.len()..].contains(':') { format!("{digits}:00{}", &t[digits.len()..]) } else { t };
    ["%H:%M", "%I:%M %p", "%I:%M%p", "%H%M"].iter().find_map(|f| Time::strptime(f, &t).ok())
}

impl CalendarView {
    pub fn new(cfg: &Config, paths: &Paths) -> Self {
        let mut v = CalendarView {
            cfg: cfg.clone(),
            paths: paths.clone(),
            cals: vec![],
            objs: vec![],
            mode: Mode::Agenda,
            anchor: today(),
            occ: vec![],
            sel: 0,
            top: 0,
            detail: false,
            form: None,
            saving: false,
            ask: None,
            tasks: None,
            jobs: Jobs::new(cfg, paths),
            loaded: (today(), today()),
            status: String::new(),
            error: false,
            twelve: cfg.calendar.twelve_hour(),
        };
        v.reload();
        // Start the agenda at the next upcoming occurrence.
        let now = Tz::LOCAL.now();
        v.sel = v.occ.iter().position(|o| o.end >= now).unwrap_or(0);
        v
    }

    fn hm(&self, t: &CalendarTime) -> String {
        t.strftime(if self.twelve { "%-I:%M %p" } else { "%H:%M" }).to_string()
    }

    fn say(&mut self, text: impl Into<String>, error: bool) {
        self.status = text.into();
        self.error = error;
    }

    fn reload(&mut self) {
        match Store::open(&self.paths).and_then(|s| {
            let cals = cal::visible_calendars(&s, &self.cfg)?;
            let objects = cal::calendar_objects(&s, &cals)?;
            Ok((cals, objects))
        }) {
            Ok((c, o)) => {
                self.cals = c;
                self.objs = o;
            }
            Err(e) => self.say(format!("{e:#}"), true),
        }
        self.fill();
    }

    /// The days shown: the agenda's weeks, or the month's whole grid
    /// (with the days before and after the month).
    fn range(&self) -> (Date, Date) {
        match self.mode {
            Mode::Agenda => (self.anchor, self.anchor + AGENDA_DAYS.days()),
            Mode::Month => month_grid(self.anchor, !self.cfg.calendar.sunday_first()),
        }
    }

    fn fill(&mut self) {
        let (from, to) = self.range();
        self.loaded = (from, to);
        let tz = Tz::LOCAL;
        let mut v: Vec<Occurrence> = cal::occurrences(&self.objs, cal::midnight(tz, from), cal::midnight(tz, to));
        v.sort_by_key(|o| (o.start, !o.all_day, o.summary.to_lowercase()));
        self.occ = v;
        self.sel = self.sel.min(self.occ.len().saturating_sub(1));
    }

    fn calendar_of(&self, o: &Occurrence) -> Option<&Calendar> {
        self.cals.iter().find(|c| c.id == o.calendar)
    }

    fn object_of(&self, o: &Occurrence) -> Option<&Object> {
        self.objs.iter().find(|x| x.calendar == o.calendar && x.url == o.url)
    }

    /// Your answer to it, if it's an invitation to you.
    fn my_answer(&self, o: &Occurrence) -> Option<String> {
        if !o.meeting {
            return None;
        }
        let obj = self.object_of(o)?;
        let master = obj.ical.children_named("VEVENT").find(|e| e.get("RECURRENCE-ID").is_none())?;
        let (org, _) = invite::people(master);
        let (_, me) = invite::identity_of(&self.cfg, master)?;
        if org.is_some_and(|p| p.email.eq_ignore_ascii_case(&me.email)) {
            return None;
        }
        invite::my_status(&obj.ical, &self.cfg)
    }

    /// Queue work behind the current action and report its result on completion.
    fn run(&mut self, what: &str, f: impl FnOnce(Config, Paths) -> anyhow::Result<String> + Send + 'static) {
        let text = self.jobs.run(what, f);
        self.say(text, false);
    }

    /// Collect completed jobs for the next status-line update.
    pub fn tick(&mut self) {
        if let Some((text, error)) = self.jobs.poll() {
            if std::mem::take(&mut self.saving) && !error { self.form = None; }
            self.say(text, error);
            self.reload();
        }
    }

    /// Transfer pending work to the reader when the screen closes.
    pub fn into_jobs(self) -> Option<Jobs> {
        self.jobs.busy().then_some(self.jobs)
    }

    pub fn key(&mut self, k: KeyEvent) -> Outcome {
        if self.saving { return Outcome::Stay; }
        if let Some(ask) = self.ask.take() {
            self.ask_key(ask, k);
            return Outcome::Stay;
        }
        if self.form.is_some() {
            self.form_key(k);
            return Outcome::Stay;
        }
        if self.tasks.is_some() {
            self.tasks_key(k);
            return Outcome::Stay;
        }
        if self.detail {
            if matches!(k.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')) {
                self.detail = false;
            }
            return Outcome::Stay;
        }
        let n = self.occ.len();
        match (self.mode, k.code) {
            (_, KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('C')) => return Outcome::Close,
            (_, KeyCode::Char('v')) => {
                self.mode = if self.mode == Mode::Agenda { Mode::Month } else { Mode::Agenda };
                if self.mode == Mode::Month {
                    self.anchor = self.occ.get(self.sel).map(|o| o.start.date()).unwrap_or(self.anchor);
                }
                self.fill();
            }
            (_, KeyCode::Char('t')) => {
                self.anchor = today();
                self.fill();
                let now = Tz::LOCAL.now();
                self.sel = self.occ.iter().position(|o| o.end >= now).unwrap_or(0);
            }
            (_, KeyCode::Char('s')) => self.sync(),
            (_, KeyCode::Char('T')) => self.tasks = Some(Tasks { sel: 0, top: 0, adding: None }),
            (_, KeyCode::Char('n')) => self.new_form(),
            (Mode::Agenda, KeyCode::Char('j') | KeyCode::Down) => self.sel = (self.sel + 1).min(n.saturating_sub(1)),
            (Mode::Agenda, KeyCode::Char('k') | KeyCode::Up) => self.sel = self.sel.saturating_sub(1),
            (Mode::Agenda, KeyCode::Char('g') | KeyCode::Home) => self.sel = 0,
            (Mode::Agenda, KeyCode::Char('G') | KeyCode::End) => self.sel = n.saturating_sub(1),
            (Mode::Agenda, KeyCode::Char(']') | KeyCode::PageDown) => {
                self.anchor += 1.week();
                self.fill();
                self.sel = 0;
            }
            (Mode::Agenda, KeyCode::Char('[') | KeyCode::PageUp) => {
                self.anchor -= 1.week();
                self.fill();
                self.sel = 0;
            }
            (Mode::Agenda, KeyCode::Enter) if n > 0 => self.detail = true,
            (Mode::Agenda, KeyCode::Char('e')) => self.edit_form(),
            (Mode::Agenda, KeyCode::Char('x') | KeyCode::Delete) => {
                if let Some(o) = self.occ.get(self.sel).cloned() {
                    if self.calendar_of(&o).is_some_and(|c| c.readonly) {
                        self.say("that calendar is read only", true);
                    } else {
                        self.ask = Some(Ask::Delete(Box::new(o)));
                    }
                }
            }
            (Mode::Agenda, KeyCode::Char(c @ ('a' | 'm' | 'D'))) => {
                let Some(o) = self.occ.get(self.sel).cloned() else { return Outcome::Stay };
                if self.my_answer(&o).is_none() {
                    self.say("that isn't an invitation to you", true);
                } else {
                    let ps = match c {
                        'a' => "ACCEPTED",
                        'm' => "TENTATIVE",
                        _ => "DECLINED",
                    };
                    self.ask = Some(Ask::Answer(Box::new(o), ps));
                }
            }
            (Mode::Month, KeyCode::Char('h') | KeyCode::Left) => self.anchor -= 1.day(),
            (Mode::Month, KeyCode::Char('l') | KeyCode::Right) => self.anchor += 1.day(),
            (Mode::Month, KeyCode::Char('k') | KeyCode::Up) => self.anchor -= 1.week(),
            (Mode::Month, KeyCode::Char('j') | KeyCode::Down) => self.anchor += 1.week(),
            (Mode::Month, KeyCode::Char(']') | KeyCode::PageDown) => {
                self.anchor = self.anchor.checked_add(1.month()).unwrap_or(self.anchor);
                self.fill();
            }
            (Mode::Month, KeyCode::Char('[') | KeyCode::PageUp) => {
                self.anchor = self.anchor.checked_sub(1.month()).unwrap_or(self.anchor);
                self.fill();
            }
            (Mode::Month, KeyCode::Enter) => {
                let day = self.anchor;
                self.mode = Mode::Agenda;
                self.fill();
                self.sel = self.occ.iter().position(|o| o.start.date() >= day).unwrap_or(0);
            }
            _ => {}
        }
        // Reload when navigation crosses the displayed date range.
        if self.range() != self.loaded {
            self.fill();
        }
        Outcome::Stay
    }

    fn sync(&mut self) {
        self.run("Syncing the calendars", |cfg, paths| {
            // Continue refreshing other accounts after one fails.
            let (mut n, mut failed) = sync_each(cal::accounts(&cfg), |a| a.label().to_owned(), |a| block_on(cal::sync(a, &paths)));
            match block_on(cal::sync_subscriptions(&cfg, &paths, false)) {
                Ok(k) => n.changes += k,
                Err(e) => failed.push(format!("subscriptions: {e:#}")),
            }
            sync_result("calendars", n, failed)
        });
    }

    fn writable(&self) -> Vec<usize> {
        self.cals.iter().enumerate().filter(|(_, c)| !c.readonly && c.has_events()).map(|(i, _)| i).collect()
    }

    fn new_form(&mut self) {
        let w = self.writable();
        if w.is_empty() {
            return self.say("no calendar to add to (turn calendars on in the account settings, then sync)", true);
        }
        let default = self.cfg.calendar.default_calendar.as_ref().and_then(|d| w.iter().position(|&i| self.cals[i].name.eq_ignore_ascii_case(d))).unwrap_or(0);
        let day = if self.mode == Mode::Month { self.anchor } else { self.occ.get(self.sel).map(|o| o.start.date()).unwrap_or(today()) };
        let start = Time::new((Tz::LOCAL.now().datetime().hour() + 1).min(23), 0, 0, 0).unwrap();
        let len = SignedDuration::from_mins(self.cfg.calendar.default_minutes.unwrap_or(60));
        let fmt = |t: Time| t.strftime(if self.twelve { "%-I:%M %p" } else { "%H:%M" }).to_string();
        let fields = [String::new(), day.strftime("%Y-%m-%d").to_string(), fmt(start), fmt(start + len), String::new()];
        self.form = Some(Form {
            editing: None,
            orig: fields.clone(),
            fields,
            all_day: false,
            cal: default,
            at: 0,
            fresh: true,
        });
    }

    fn edit_form(&mut self) {
        let Some(o) = self.occ.get(self.sel).cloned() else { return };
        let Some(c) = self.calendar_of(&o) else { return };
        if c.readonly {
            return self.say("that calendar is read only", true);
        }
        let w = self.writable();
        let Some(original) = self.object_of(&o).cloned() else { return };
        let cal_at = w.iter().position(|&i| self.cals[i].id == o.calendar).unwrap_or(0);
        let fields = [o.summary.clone(), o.start.strftime("%Y-%m-%d").to_string(), self.hm(&o.start), self.hm(&o.end), o.location.clone()];
        self.form = Some(Form {
            orig: fields.clone(),
            fields,
            all_day: o.all_day,
            editing: Some((o, original)),
            cal: cal_at,
            at: 0,
            fresh: true,
        });
    }

    fn form_key(&mut self, k: KeyEvent) {
        let ncal = self.writable().len();
        let Some(f) = &mut self.form else { return };
        match k.code {
            KeyCode::Esc => self.form = None,
            KeyCode::Tab | KeyCode::Down => (f.at, f.fresh) = ((f.at + 1) % 7, true),
            KeyCode::BackTab | KeyCode::Up => (f.at, f.fresh) = ((f.at + 6) % 7, true),
            KeyCode::Enter => self.save_form(),
            KeyCode::Char(' ') if f.at == 5 => f.all_day = !f.all_day,
            KeyCode::Left if f.at == 6 && f.editing.is_none() => f.cal = (f.cal + ncal.max(1) - 1) % ncal.max(1),
            KeyCode::Right | KeyCode::Char(' ') if f.at == 6 && f.editing.is_none() => f.cal = (f.cal + 1) % ncal.max(1),
            KeyCode::Left | KeyCode::Right | KeyCode::End if f.at < 5 => f.fresh = false,
            KeyCode::Backspace if f.at < 5 => {
                f.fresh = false;
                f.fields[f.at].pop();
            }
            KeyCode::Char('u') if f.at < 5 && k.modifiers.contains(KeyModifiers::CONTROL) => f.fields[f.at].clear(),
            KeyCode::Char(c) if f.at < 5 => {
                if std::mem::take(&mut f.fresh) {
                    f.fields[f.at].clear();
                }
                f.fields[f.at].push(c)
            }
            _ => {}
        }
    }

    fn save_form(&mut self) {
        // Keep the original version and all entered values until this job succeeds.
        if self.jobs.busy() { return self.say("Wait for the calendar operation to finish before saving.", false); }
        let Some(f) = &self.form else { return };
        let Some(day) = parse_date(&f.fields[1]) else { return self.say(format!("Date: {}: like 2026-12-14, today or tomorrow", f.fields[1]), true) };
        // Default new events to the local zone and preserve the zone of existing events.
        let local_name = || cal::local_zone().map(|z| z.name().to_string());
        let tz = f.editing.as_ref().and_then(|(o, _)| o.tzid.clone()).or_else(local_name);
        let (start, end) = if f.all_day {
            (day.to_datetime(Time::MIN), day.to_datetime(Time::MIN))
        } else {
            let Some(s) = parse_time(&f.fields[2]) else { return self.say(format!("Starts: {}: like 14:30 or 2:30 pm", f.fields[2]), true) };
            let Some(e) = parse_time(&f.fields[3]) else { return self.say(format!("Ends: {}: like 15:30 or 3:30 pm", f.fields[3]), true) };
            let changed = |i: usize| f.fields[i].trim() != f.orig[i].trim();
            let was = f.editing.as_ref().filter(|(o, _)| !o.all_day).map(|(o, _)| (o.start, o.end));
            let ez = tz.as_deref().map(cal::zone).unwrap_or(Tz::LOCAL);
            match timed_span(was, ez, day, s, e, changed(1) || changed(2), changed(3)) {
                Some(span) => span,
                None => return self.say("that time doesn't exist here (a clock change)", true),
            }
        };
        let title = Some(f.fields[0].trim().to_string()).filter(|t| !t.is_empty()).unwrap_or_else(|| "New Event".into());
        let location = f.fields[4].trim().to_string();
        let all_day = f.all_day;
        let w = self.writable();
        match f.editing.clone() {
            None => {
                let Some(c) = w.get(f.cal).map(|&i| self.cals[i].clone()) else { return };
                let alert = self.cfg.calendar.default_alert.map(Alert::Before).unwrap_or(Alert::None);
                let e = Edit {
                    summary: title.clone(),
                    location,
                    all_day,
                    start,
                    end,
                    repeat: Repeat::Never,
                    tz,
                    alert,
                    busy: Some(true),
                    ..Default::default()
                };
                self.form = None;
                self.anchor = self.anchor.min(day);
                self.run("Adding the event", move |cfg, paths| {
                    block_on(cal::create(&cfg.pim_account(&c.account)?, &paths, &c, &e))?;
                    Ok(format!("added {title} to {}", c.name))
                });
            }
            Some((occ, o)) => {
                let Some(c) = self.cals.iter().find(|x| x.id == o.calendar).cloned() else { return };
                let end = if all_day && occ.all_day {
                    let last = occ.end.date().yesterday().unwrap_or(occ.start.date());
                    let days = last.duration_since(occ.start.date()).max(SignedDuration::ZERO);
                    let Ok(end) = start.checked_add(days) else { return self.say("End date is out of range", true) };
                    end
                } else { end };
                let e = Edit {
                    summary: title.clone(),
                    location,
                    description: occ.description.clone(),
                    all_day,
                    start,
                    end,
                    repeat: Repeat::Keep,
                    tz,
                    alert: Alert::Keep,
                    ..Default::default()
                };
                if occ.recurring {
                    self.ask = Some(Ask::Save(Box::new((occ, o, c, e))));
                    return;
                }
                self.saving = true;
                self.run("Saving the event", move |cfg, paths| {
                    block_on(cal::update(&cfg.pim_account(&c.account)?, &paths, &c, &o, &occ.uid, &e))?;
                    Ok(format!("saved {title}"))
                });
            }
        }
    }

    fn ask_key(&mut self, ask: Ask, k: KeyEvent) {
        match ask {
            Ask::Delete(occ) => {
                let Some(mut o) = self.object_of(&occ).cloned() else { return };
                let Some(c) = self.calendar_of(&occ).cloned() else { return };
                let one = match (k.code, occ.recurring) {
                    (KeyCode::Char('o'), true) => true,
                    (KeyCode::Char('a'), true) | (KeyCode::Char('y'), false) => false,
                    (KeyCode::Esc | KeyCode::Char('n'), _) => return,
                    _ => {
                        self.ask = Some(Ask::Delete(occ));
                        return;
                    }
                };
                o.graph.overwrite = true;
                let name = occ.summary.clone();
                self.run("Deleting", move |cfg, paths| {
                    let acct = cfg.pim_account(&c.account)?;
                    if one {
                        block_on(cal::delete_one(&acct, &paths, &c, &o, &occ))?;
                        Ok(format!("deleted {name} on {}", occ.start.strftime("%a %-d %b")))
                    } else {
                        block_on(cal::delete(&acct, &paths, &c, &o))?;
                        Ok(format!("deleted {name}"))
                    }
                });
            }
            Ask::Save(b) => {
                let (occ, o, c, e) = *b;
                let which = match k.code {
                    KeyCode::Char(ch @ ('o' | 'f' | 'a')) => ch,
                    KeyCode::Esc | KeyCode::Char('n') => return self.say("not saved", false),
                    _ => {
                        self.ask = Some(Ask::Save(Box::new((occ, o, c, e))));
                        return;
                    }
                };
                let name = e.summary.clone();
                self.saving = true;
                self.run("Saving the event", move |cfg, paths| {
                    let acct = cfg.pim_account(&c.account)?;
                    match which {
                        'o' => {
                            block_on(cal::update_one(&acct, &paths, &c, &o, &occ, &e))?;
                            Ok(format!("saved {name} (this time)"))
                        }
                        'f' => {
                            block_on(cal::update_following(&acct, &paths, &c, &o, &occ, &e))?;
                            Ok(format!("saved {name} (from this time on)"))
                        }
                        _ => {
                            // Editing a later occurrence must preserve the series start date.
                            let mut series = e.clone();
                            cal::anchor_series_edit(&o, &occ, &mut series);
                            block_on(cal::update(&acct, &paths, &c, &o, &occ.uid, &series))?;
                            Ok(format!("saved {name} (every time)"))
                        }
                    }
                });
            }
            Ask::Answer(occ, ps) => {
                if !matches!(k.code, KeyCode::Char('y') | KeyCode::Enter) {
                    return self.say("not answered", false);
                }
                let Some(o) = self.object_of(&occ).cloned() else { return };
                let Some(c) = self.calendar_of(&occ).cloned() else { return };
                self.run("Answering", move |cfg, paths| block_on(invite::respond(&cfg, &paths, &o, &c, ps, Some(""))));
            }
        }
    }

    fn tasks_key(&mut self, k: KeyEvent) {
        let list = cal::tasks(&self.objs);
        let Some(t) = &mut self.tasks else { return };
        if let Some(text) = &mut t.adding {
            match k.code {
                KeyCode::Esc => t.adding = None,
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char(c) => text.push(c),
                KeyCode::Enter => {
                    let title = text.trim().to_string();
                    t.adding = None;
                    if title.is_empty() {
                        return;
                    }
                    let Some(c) = self.cals.iter().find(|c| c.has_tasks() && !c.readonly).cloned() else {
                        return self.say("none of your calendars takes tasks", true);
                    };
                    self.run("Adding the task", move |cfg, paths| {
                        block_on(cal::create_task(&cfg.pim_account(&c.account)?, &paths, &c, &title, None))?;
                        Ok(format!("added {title}"))
                    });
                }
                _ => {}
            }
            return;
        }
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('T') => self.tasks = None,
            KeyCode::Char('j') | KeyCode::Down => t.sel = (t.sel + 1).min(list.len().saturating_sub(1)),
            KeyCode::Char('k') | KeyCode::Up => t.sel = t.sel.saturating_sub(1),
            KeyCode::Char('n') => t.adding = Some(String::new()),
            KeyCode::Char(' ') | KeyCode::Enter => {
                let Some(task) = list.get(t.sel).cloned() else { return };
                let Some(o) = self.objs.iter().find(|x| x.url == task.url).cloned() else { return };
                let Some(c) = self.cals.iter().find(|x| x.id == task.calendar).cloned() else { return };
                if c.readonly {
                    return self.say("that list is read only", true);
                }
                self.run(if task.done { "Reopening" } else { "Ticking off" }, move |cfg, paths| {
                    block_on(cal::set_task_done(&cfg.pim_account(&c.account)?, &paths, &c, &o, &task.uid, !task.done))?;
                    Ok(format!("{} {}", task.summary, if task.done { "is open again" } else { "is done" }))
                });
            }
            _ => {}
        }
    }


    pub fn draw(&mut self, f: &mut Frame, area: Rect) {
        f.render_widget(Clear, area);
        let [head, body, foot] = Layout::vertical([Constraint::Length(1), Constraint::Min(0), Constraint::Length(2)]).areas(area);
        let (from, to) = self.range();
        let title = match self.mode {
            Mode::Agenda => format!(" Calendar — {} to {}", from.strftime("%a %-d %b"), (to - 1.day()).strftime("%a %-d %b %Y")),
            Mode::Month => format!(" Calendar — {}", self.anchor.strftime("%B %Y")),
        };
        let busy = if self.jobs.busy() { "  (working…)" } else { "" };
        f.render_widget(Paragraph::new(Line::from(vec![Span::styled(title, Style::new().add_modifier(Modifier::BOLD)), Span::raw(busy)])), head);
        match self.mode {
            Mode::Agenda => self.draw_agenda(f, body),
            Mode::Month => self.draw_month(f, body),
        }
        let keys = match self.mode {
            Mode::Agenda => " j k move  Enter details  [ ] week  t today  v month  n new  e edit  x delete  a m D answer  T tasks  s sync  Esc back",
            Mode::Month => " h j k l day  [ ] month  Enter that day's agenda  t today  v agenda  n new  T tasks  s sync  Esc back",
        };
        let st = Style::new().fg(if self.error { Color::Red } else { Color::Gray });
        f.render_widget(Paragraph::new(vec![Line::styled(self.status.clone(), st), Line::styled(keys, Style::new().fg(Color::DarkGray))]), foot);
        if self.detail {
            self.draw_detail(f, area);
        }
        if self.tasks.is_some() {
            self.draw_tasks(f, area);
        }
        if self.form.is_some() {
            self.draw_form(f, area);
        }
        if let Some(a) = &self.ask {
            let text = match a {
                Ask::Delete(o) if self.calendar_of(o).is_some_and(thurn_core::graph_calendar::is_graph) =>
                    format!("Exchange may delete newer changes. Delete “{}”? {}", o.summary,
                        if o.recurring { "o this time, a all, Esc keep" } else { "y / n" }),
                Ask::Delete(o) if o.recurring => format!("Delete “{}”: o only this time, a every time, Esc keep", o.summary),
                Ask::Delete(o) => format!("Delete “{}”? y / n", o.summary),
                Ask::Save(b) => format!("“{}” repeats. Change o only this time, f this and following, a every time, Esc cancel", b.0.summary),
                Ask::Answer(o, ps) => format!(
                    "Answer “{}” {}: this mails the organizer. y / n",
                    o.summary,
                    match *ps {
                        "ACCEPTED" => "Accept",
                        "TENTATIVE" => "Maybe",
                        _ => "Decline",
                    }
                ),
            };
            let h = (text.chars().count() as u16).div_ceil(66) + 2;
            popup(f, area, " Confirm ", vec![Line::raw(text)], 70, h);
        }
    }

    fn draw_agenda(&mut self, f: &mut Frame, area: Rect) {
        let mut lines: Vec<Line> = vec![];
        let mut sel_line = 0;
        let mut day: Option<Date> = None;
        let today = today();
        for (i, o) in self.occ.iter().enumerate() {
            let d = o.start.in_zone(Tz::LOCAL).date();
            if day != Some(d) {
                if day.is_some() {
                    lines.push(Line::raw(""));
                }
                let mut style = Style::new().add_modifier(Modifier::BOLD);
                if d == today {
                    style = style.fg(Color::Red);
                }
                lines.push(Line::styled(format!(" {}{}", d.strftime("%A %-d %B"), if d == today { " — today" } else { "" }), style));
                day = Some(d);
            }
            let when = if o.all_day { "all day".to_string() } else { format!("{}–{}", self.hm(&o.start), self.hm(&o.end)) };
            let mut spans = vec![Span::raw(format!("   {when:<17} ")), Span::raw(o.summary.clone())];
            if !o.location.is_empty() {
                spans.push(Span::styled(format!("  @ {}", o.location), Style::new().fg(Color::DarkGray)));
            }
            if let Some(c) = self.calendar_of(o) {
                spans.push(Span::styled(format!("  [{}]", c.name), Style::new().fg(Color::DarkGray)));
            }
            if o.recurring {
                spans.push(Span::styled("  ↻", Style::new().fg(Color::DarkGray)));
            }
            if let Some(a) = self.my_answer(o) {
                let p = invite::Person { email: String::new(), name: None, partstat: a.clone() };
                let color = if a == "NEEDS-ACTION" { Color::Yellow } else { Color::DarkGray };
                spans.push(Span::styled(format!("  (you: {})", p.status()), Style::new().fg(color)));
            }
            if i == self.sel {
                sel_line = lines.len();
                spans = spans.into_iter().map(|s| s.style(Style::new().add_modifier(Modifier::REVERSED))).collect();
            }
            lines.push(Line::from(spans));
        }
        if lines.is_empty() {
            lines.push(Line::styled(" Nothing in these weeks.  n adds an event; ] the next week.", Style::new().fg(Color::DarkGray)));
        }
        let h = area.height.saturating_sub(2) as usize;
        if sel_line < self.top {
            self.top = sel_line.saturating_sub(1);
        } else if sel_line >= self.top + h {
            self.top = sel_line + 1 - h;
        }
        let shown: Vec<Line> = lines.into_iter().skip(self.top).collect();
        f.render_widget(Paragraph::new(shown).block(Block::new().borders(Borders::ALL)), area);
    }

    fn draw_month(&self, f: &mut Frame, area: Rect) {
        let block = Block::new().borders(Borders::ALL);
        let inner = block.inner(area);
        f.render_widget(block, area);
        let first = self.anchor.first_of_month();
        let monday_first = !self.cfg.calendar.sunday_first();
        let (start, _) = month_grid(self.anchor, monday_first);
        let names = if monday_first { ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"] } else { ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"] };
        let [heads, grid] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
        let cols = Layout::horizontal([Constraint::Ratio(1, 7); 7]).split(heads);
        for (i, n) in names.iter().enumerate() {
            f.render_widget(Paragraph::new(Span::styled(*n, Style::new().add_modifier(Modifier::BOLD))), cols[i]);
        }
        let rows = Layout::vertical([Constraint::Ratio(1, 6); 6]).split(grid);
        let today = today();
        for r in 0..6 {
            let cells = Layout::horizontal([Constraint::Ratio(1, 7); 7]).split(rows[r]);
            for c in 0..7 {
                let d = start + ((r * 7 + c) as i64).days();
                let mut style = Style::new();
                if d.month() != first.month() {
                    style = style.fg(Color::DarkGray);
                }
                let mut head = Style::new().add_modifier(Modifier::BOLD);
                if d == today {
                    head = head.fg(Color::Red);
                }
                if d == self.anchor {
                    head = head.add_modifier(Modifier::REVERSED);
                }
                let mut lines = vec![Line::styled(format!("{:>2}", d.day()), head)];
                let w = cells[c].width.saturating_sub(1) as usize;
                for o in self.occ.iter().filter(|o| o.start.in_zone(Tz::LOCAL).date() == d) {
                    let t = if o.all_day { o.summary.clone() } else { format!("{} {}", o.start.strftime(if self.twelve { "%-I%P" } else { "%H:%M" }), o.summary) };
                    lines.push(Line::styled(t.chars().take(w).collect::<String>(), style));
                }
                f.render_widget(Paragraph::new(lines), cells[c]);
            }
        }
    }

    fn draw_detail(&self, f: &mut Frame, area: Rect) {
        let Some(o) = self.occ.get(self.sel) else { return };
        let mut lines = vec![Line::styled(o.summary.clone(), Style::new().add_modifier(Modifier::BOLD)), Line::raw("")];
        let when = if o.all_day {
            let last = o.end.date().yesterday().unwrap_or(o.start.date());
            if last > o.start.date() { format!("{} – {}", o.start.strftime("%a %-d %b %Y"), last.strftime("%a %-d %b %Y")) } else { format!("{} (all day)", o.start.strftime("%a %-d %b %Y")) }
        } else {
            format!("{} {}–{}", o.start.strftime("%a %-d %b %Y"), self.hm(&o.start), self.hm(&o.end))
        };
        let mut kv = |k: &str, v: String| {
            if !v.trim().is_empty() {
                lines.push(Line::from(vec![Span::styled(format!("{k:>10}  "), Style::new().fg(Color::DarkGray)), Span::raw(v)]));
            }
        };
        kv("When", when);
        if o.recurring {
            kv("Repeats", o.rrule.as_deref().map(cal::describe_rule).unwrap_or_else(|| "yes".into()));
        }
        kv("Where", o.location.clone());
        kv("Calendar", self.calendar_of(o).map(|c| format!("{} ({})", c.name, self.cfg.account_label(&c.account))).unwrap_or_default());
        kv("Link", o.link.clone());
        if let Some(obj) = self.object_of(o)
            && let Some(master) = obj.ical.children_named("VEVENT").find(|e| e.get("RECURRENCE-ID").is_none())
        {
            let (org, people) = invite::people(master);
            if let Some(org) = org {
                kv("Organizer", org.name.clone().map(|n| format!("{n} <{}>", org.email)).unwrap_or(org.email));
            }
            for p in people {
                let who = p.name.clone().map(|n| format!("{n} <{}>", p.email)).unwrap_or(p.email.clone());
                kv("Invited", format!("{who} — {}", p.status()));
            }
        }
        if !o.description.trim().is_empty() {
            lines.push(Line::raw(""));
            for l in o.description.lines().take(20) {
                lines.push(Line::raw(l.to_string()));
            }
        }
        lines.push(Line::raw(""));
        lines.push(Line::styled("Esc closes", Style::new().fg(Color::DarkGray)));
        let h = (lines.len() as u16 + 2).min(area.height);
        popup(f, area, " Event ", lines, 80, h);
    }

    fn draw_tasks(&mut self, f: &mut Frame, area: Rect) {
        let list = cal::tasks(&self.objs);
        let Some(t) = &mut self.tasks else { return };
        t.sel = t.sel.min(list.len().saturating_sub(1));
        // Keep task controls visible while the list scrolls.
        let rows = (area.height.saturating_sub(2) as usize).saturating_sub(4);
        t.top = scroll_top(t.top, t.sel, rows);
        let w = 70.min(area.width.saturating_sub(2)).saturating_sub(2) as usize;
        let mut lines: Vec<Line> = vec![];
        for (i, task) in list.iter().enumerate().skip(t.top).take(rows.max(1)) {
            let due = task.due.map(|d| format!("  due {}", d.strftime("%a %-d %b"))).unwrap_or_default();
            let mut style = Style::new();
            if task.done {
                style = style.fg(Color::DarkGray).add_modifier(Modifier::CROSSED_OUT);
            }
            if i == t.sel {
                style = style.add_modifier(Modifier::REVERSED);
            }
            let text = format!(" [{}] {}{due}", if task.done { "x" } else { " " }, task.summary);
            lines.push(Line::styled(text.chars().take(w).collect::<String>(), style));
        }
        if lines.is_empty() {
            lines.push(Line::styled(" No tasks.", Style::new().fg(Color::DarkGray)));
        }
        lines.push(Line::raw(""));
        match &t.adding {
            Some(text) => {
                // Show the end of the title so the insertion point stays visible.
                let room = w.saturating_sub(40).max(10);
                let n = text.chars().count();
                let tail: String = text.chars().skip(n.saturating_sub(room)).collect();
                lines.push(Line::raw(format!(" New task: {tail}▏  (Enter adds, Esc cancels)")))
            }
            None => lines.push(Line::styled(" Space done / not done  n new task  Esc back", Style::new().fg(Color::DarkGray))),
        }
        let h = (lines.len() as u16 + 2).min(area.height);
        popup(f, area, " Tasks ", lines, 70, h);
    }

    fn draw_form(&self, f: &mut Frame, area: Rect) {
        let Some(form) = &self.form else { return };
        let w = self.writable();
        let mut lines = vec![];
        for (i, label) in LABELS.iter().enumerate() {
            let dim = form.all_day && (i == 2 || i == 3);
            let mut style = Style::new();
            if dim {
                style = style.fg(Color::DarkGray);
            }
            // Initially select the whole value for replacement. Cursor movement switches to
            // editing in place.
            let value = match (form.at == i, form.fresh) {
                (true, true) => Span::styled(form.fields[i].clone(), style.add_modifier(Modifier::REVERSED)),
                (true, false) => Span::styled(format!("{}▏", form.fields[i]), style.add_modifier(Modifier::UNDERLINED)),
                _ => Span::styled(form.fields[i].clone(), style),
            };
            lines.push(Line::from(vec![Span::styled(format!("{label:>10}  "), Style::new().fg(Color::DarkGray)), value]));
        }
        let mark = |on: bool| if on { "[x]" } else { "[ ]" };
        let st = |i: usize| if form.at == i { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() };
        lines.push(Line::from(vec![Span::styled(format!("{:>10}  ", "All day"), Style::new().fg(Color::DarkGray)), Span::styled(mark(form.all_day), st(5))]));
        let cal_name = w.get(form.cal).map(|&i| format!("{} ({})", self.cals[i].name, self.cfg.account_label(&self.cals[i].account))).unwrap_or_default();
        let cal_text = if form.editing.is_some() { cal_name } else { format!("◂ {cal_name} ▸") };
        lines.push(Line::from(vec![Span::styled(format!("{:>10}  ", "Calendar"), Style::new().fg(Color::DarkGray)), Span::styled(cal_text, st(6))]));
        lines.push(Line::raw(""));
        lines.push(Line::styled(" Tab next  typing replaces, → keeps  Enter save  Esc cancel", Style::new().fg(Color::DarkGray)));
        lines.push(Line::styled(" dates 2026-12-14 / today / tomorrow     times 14:30 / 2pm", Style::new().fg(Color::DarkGray)));
        let title = if form.editing.is_some() { " Edit Event " } else { " New Event " };
        popup(f, area, title, lines, 76, 12);
    }
}

fn popup(f: &mut Frame, area: Rect, title: &str, lines: Vec<Line>, width: u16, height: u16) {
    let w = width.min(area.width.saturating_sub(2));
    let h = height.min(area.height.saturating_sub(2));
    let r = Rect { x: area.x + (area.width.saturating_sub(w)) / 2, y: area.y + (area.height.saturating_sub(h)) / 2, width: w, height: h };
    f.render_widget(Clear, r);
    let block = Block::new().borders(Borders::ALL).border_style(Style::new().fg(Color::Cyan)).title(title.to_string());
    f.render_widget(Paragraph::new(lines).block(block).wrap(Wrap { trim: false }), r);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_save_keeps_the_form_and_the_original_version() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let paths = Paths { config_file: home.path().join("config.toml"), data_dir: home.path().join("data") };
        let store = Store::open(&paths)?;
        let id = store.upsert_calendar(thurn_core::config::LOCAL_PIM, "/local", "Local", "", false, false)?;
        let event = concat!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:one\r\nSUMMARY:Original\r\n",
            "DTSTART:20261210T090000Z\r\nDTEND:20261210T100000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        );
        store.put_event(id, "one.ics", "v1", event)?;
        let mut view = CalendarView::new(&toml::from_str("")?, &paths);
        view.anchor = d(2026, 12, 9);
        view.reload();
        view.edit_form();
        view.form.as_mut().unwrap().fields[0] = "My edit".into();
        store.put_event(id, "one.ics", "v2", &event.replace("Original", "Other edit"))?;
        view.reload();
        view.save_form();
        assert!(view.saving, "{}", view.status);
        let start = std::time::Instant::now();
        while view.jobs.busy() {
            assert!(start.elapsed().as_secs() < 10);
            std::thread::sleep(std::time::Duration::from_millis(10));
            view.tick();
        }
        assert!(view.error && !view.saving, "{}", view.status);
        assert!(view.status.contains("Item changed"), "{}", view.status);
        let form = view.form.as_ref().unwrap();
        assert_eq!(form.fields[0], "My edit");
        assert_eq!(form.editing.as_ref().unwrap().1.etag, "v1");
        assert_eq!(view.occ[0].summary, "Other edit");
        Ok(())
    }

    #[test]
    fn typed_dates_and_times() {
        assert_eq!(parse_date("2026-12-14"), Date::new(2026, 12, 14).ok());
        assert_eq!(parse_date("tomorrow"), Some(today() + 1.day()));
        assert_eq!(parse_time("2pm"), Time::new(14, 0, 0, 0).ok());
        assert_eq!(parse_time("9:15"), Time::new(9, 15, 0, 0).ok());
        assert_eq!(parse_time("1430"), Time::new(14, 30, 0, 0).ok());
        assert!(parse_time("soon").is_none());
    }

    fn d(y: i16, m: i8, day: i8) -> Date {
        Date::new(y, m, day).unwrap()
    }

    fn t(h: i8, m: i8) -> Time {
        Time::new(h, m, 0, 0).unwrap()
    }

    #[test]
    fn month_grid_includes_the_leading_and_trailing_days() {
        assert_eq!(month_grid(d(2026, 12, 14), true), (d(2026, 11, 30), d(2027, 1, 11)));
        assert_eq!(month_grid(d(2026, 12, 14), false), (d(2026, 11, 29), d(2027, 1, 10)));
        assert_ne!(month_grid(d(2026, 12, 31), true), month_grid(d(2027, 1, 1), true));
        assert_eq!(month_grid(d(2026, 12, 1), true), month_grid(d(2026, 12, 31), true));
    }

    #[test]
    fn scrolling_keeps_the_selection_visible() {
        assert_eq!(scroll_top(0, 3, 5), 0);
        assert_eq!(scroll_top(0, 7, 5), 3);
        assert_eq!(scroll_top(3, 1, 5), 1);
        assert_eq!(scroll_top(2, 4, 5), 2);
        assert_eq!(scroll_top(0, 4, 0), 4);
    }

    fn at(tz: Tz, day: Date, time: Time) -> CalendarTime {
        cal::at_local(tz, day.to_datetime(time)).unwrap().in_zone(Tz::LOCAL)
    }

    #[test]
    fn untouched_times_keep_the_events_zone_and_length() {
        let ny = cal::zone("America/New_York");
        let ws = at(ny, d(2026, 12, 14), t(9, 0));
        let we = at(ny, d(2026, 12, 16), t(17, 0));
        let (ls, le) = (ws.datetime(), we.datetime());
        // Editing only the title must preserve the original zone and times.
        let (s, e) = timed_span(Some((ws, we)), ny, ls.date(), ls.time(), le.time(), false, false).unwrap();
        assert_eq!((s, e), (d(2026, 12, 14).to_datetime(t(9, 0)), d(2026, 12, 16).to_datetime(t(17, 0))));
        // Moving the start date should preserve the event's full duration.
        let (s, e) = timed_span(Some((ws, we)), ny, ls.date() + 1.day(), ls.time(), le.time(), true, false).unwrap();
        assert_eq!((s, e), (d(2026, 12, 15).to_datetime(t(9, 0)), d(2026, 12, 17).to_datetime(t(17, 0))));
        // Preserve a missing DTEND on an unrelated edit.
        let (s, e) = timed_span(Some((ws, ws)), ny, ls.date(), ls.time(), ls.time(), false, false).unwrap();
        assert_eq!(s, e);
    }

    #[test]
    fn editing_the_end_time_preserves_the_local_day_offset() {
        let ny = cal::zone("America/New_York");
        let day = d(2026, 12, 14);
        let last = d(2026, 12, 16);
        // The editor accepts a local clock time without an end date. Keep the
        // one-hour edit on the same local day regardless of the machine's zone.
        let ws = at(Tz::LOCAL, day, t(9, 0));
        let we = at(Tz::LOCAL, last, t(17, 0));
        let (_, end) = timed_span(Some((ws, we)), ny, day, t(9, 0), t(18, 0), false, true).unwrap();
        assert_eq!(end, at(Tz::LOCAL, last, t(18, 0)).in_zone(ny).datetime());
    }

    #[test]
    fn editing_a_same_day_event_to_end_at_local_midnight_rolls_forward() {
        let ny = cal::zone("America/New_York");
        let day = d(2026, 12, 14);
        let ws = at(Tz::LOCAL, day, t(22, 0));
        let we = at(Tz::LOCAL, day, t(23, 0));
        let (_, end) = timed_span(Some((ws, we)), ny, day, t(22, 0), t(0, 0), false, true).unwrap();
        assert_eq!(end, at(Tz::LOCAL, d(2026, 12, 15), t(0, 0)).in_zone(ny).datetime());
    }

    #[test]
    fn new_events_end_the_next_day_when_the_end_is_earlier() {
        let (s, e) = timed_span(None, Tz::LOCAL, d(2026, 12, 14), t(22, 0), t(1, 0), true, true).unwrap();
        assert_eq!((s, e), (d(2026, 12, 14).to_datetime(t(22, 0)), d(2026, 12, 15).to_datetime(t(1, 0))));
        let (s, e) = timed_span(None, Tz::LOCAL, d(2026, 12, 14), t(9, 0), t(10, 0), true, true).unwrap();
        assert_eq!((s, e), (d(2026, 12, 14).to_datetime(t(9, 0)), d(2026, 12, 14).to_datetime(t(10, 0))));
    }
}
