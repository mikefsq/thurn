//! Small calendar dialogs.
use super::{editor::{date_of, fields, hex, picked}, feed, jobs, tasks, ui};
use crate::{Gui, addresses::strings, windows::{Frame, Screen}};
use jiff::{ToSpan, civil::{Date, DateTime}};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{cell::{Cell, RefCell}, rc::Rc, sync::{Arc, OnceLock}};
use thurn_app::{accounts, config::LOCAL_PIM, events::{save::Scope, text::{palette, repeat_day, repeat_until}}, jobs::work, runtime};
use thurn_ical::ical::RRule;
use thurn_mail::{compose::parse_addrs, send::block_on};
use thurn_pim::{calendar::{self as cal, CollectionKind, DAY_CODES, NTH, Object, Occurrence, Tz}, graph_calendar, invite};

crate::screen!(crate::ui::calendar => RepeatDialog, ProposeDialog, DelegateDialog, NewCollection, NewSubscription, LinkDialog);

/// Parent for dialogs of the calendar.
pub fn parent(g: &Gui) -> Option<Rc<Frame>> { g.calendar.frame.borrow().clone().or_else(|| g.main_frame()) }

/// Callback of an open dialog. It holds nothing alive.
pub fn on<S: Screen>(g: &Gui, window: &S, frame: &Rc<Frame>, run: impl Fn(&Rc<Gui>, &S, &Rc<Frame>) + 'static) -> impl Fn() + 'static {
    let (g, window, frame) = (g.weak(), window.as_weak(), Rc::downgrade(frame));
    move || if let (Some(g), Some(window), Some(frame)) = (g.upgrade(), window.upgrade(), frame.upgrade()) { run(&g, &window, &frame); }
}

/// Which events of a series an edit changes. None keeps everything.
pub async fn scope(g: &Gui, parent: Option<&Rc<Frame>>, summary: &str, detail: &str, scopes: &'static [Scope]) -> Option<Scope> {
    let mut buttons = vec!["Cancel"];
    buttons.extend(scopes.iter().map(|s| match s {
        Scope::One => "This Occurrence",
        Scope::Following => "This and Following",
        Scope::Series => "Entire Series",
    }));
    let i = g.choose(parent, "Which events should change?", &format!("{summary}\n{detail}"), &buttons, None).await;
    scopes.get(i.checked_sub(1)?).copied()
}

const FREQUENCIES: [&str; 4] = ["DAILY", "WEEKLY", "MONTHLY", "YEARLY"];

/// Custom repeat rule from `start`. None after Cancel.
pub async fn repeat(g: &Gui, parent: &Rc<Frame>, start: Date, zone: Option<Tz>, current: Option<&str>) -> Option<String> {
    let d = ui::RepeatDialog::new().ok()?;
    fields(&d);
    let old = current.and_then(RRule::parse).unwrap_or_default();
    let field = |name: &str| old.fields().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.to_owned());
    let days: Vec<String> = field("BYDAY").map(|v| v.split(',').map(str::to_owned).collect()).unwrap_or_default();
    let month_day = field("BYMONTHDAY").and_then(|v| v.parse::<i64>().ok()).unwrap_or(start.day().into());
    let (count, until) = (field("COUNT").and_then(|v| v.parse::<i32>().ok()), field("UNTIL").and_then(|v| repeat_day(&v, zone.unwrap_or(Tz::UTC))));
    let (code, day_name) = DAY_CODES[start.weekday().to_monday_zero_offset() as usize];
    let week = i32::from((start.day() - 1) / 7 + 1);
    let nth = if week >= 4 && start.day() + 7 > start.days_in_month() { -1 } else { week };
    let freq = field("FREQ").and_then(|v| FREQUENCIES.iter().position(|f| v.eq_ignore_ascii_case(f))).unwrap_or(1);
    d.set_freq(freq as i32);
    d.set_every(field("INTERVAL").and_then(|v| v.parse().ok()).unwrap_or(1));
    d.set_day_names(strings(DAY_CODES.iter().map(|(_, name)| name[..2].to_owned())));
    d.set_days(ModelRc::new(VecModel::from_iter(DAY_CODES.iter().map(|(c, _)| if days.is_empty() { *c == code } else { days.iter().any(|d| d == c) }))));
    d.set_on_day_text(format!("on day {month_day}").into());
    d.set_on_nth_text(format!("on the {} {day_name}", NTH.iter().find(|(n, _)| *n == nth).map_or("first", |(_, t)| *t)).into());
    d.set_on(days.iter().any(|d| d.len() > 2).into());
    d.set_ends(if count.is_some() { 1 } else if until.is_some() { 2 } else { 0 });
    d.set_times(count.unwrap_or(10));
    d.set_until(date_of(until.unwrap_or(start + 90.days())));
    let (tx, rx) = async_channel::bounded(1);
    let frame = g.open_modal(&d, Some(parent));
    d.on_accepted(on(g, &d, &frame, move |_, d, frame| {
        let mut rule = RRule::default();
        let freq = d.get_freq();
        rule.set("FREQ", FREQUENCIES[freq as usize]);
        if d.get_every() > 1 { rule.set("INTERVAL", d.get_every()); }
        if freq == 1 {
            let days: Vec<_> = DAY_CODES.iter().zip(d.get_days().iter()).filter(|(_, on)| *on).map(|((code, _), _)| *code).collect();
            if !days.is_empty() { rule.set("BYDAY", days.join(",")); }
        }
        if freq == 3 { rule.set("BYMONTH", start.month()); }
        if freq >= 2 {
            if d.get_on() == 1 { rule.set("BYDAY", format!("{nth}{code}")); } else { rule.set("BYMONTHDAY", month_day); }
        }
        match d.get_ends() {
            1 => rule.set("COUNT", d.get_times()),
            2 => if let Some(day) = picked(d.get_until()) { rule.set("UNTIL", repeat_until(day, zone)); },
            _ => {}
        }
        let _ = tx.try_send(rule.to_string());
        frame.close();
    }));
    drop((d, frame));
    rx.recv().await.ok()
}

/// Ask the organizer for another time, for this occurrence only.
pub fn propose(g: &Gui, o: &Object, occ: &Occurrence, route: &str, graph: bool) {
    let Ok(d) = ui::ProposeDialog::new() else { return };
    let time = |t: cal::CalendarTime| t.in_zone(Tz::LOCAL).strftime("%Y-%m-%d %H:%M").to_string();
    d.set_heading(format!("{} — Propose New Time", occ.summary).into());
    d.set_start(time(occ.start).into());
    d.set_end(time(occ.end).into());
    let when = if occ.recurring { "For this time only. Your local time." } else { "Your local time." };
    let action = if graph { "Microsoft 365 sends a tentative response with the proposed time." } else { "Send the proposal to the organizer. Your event stays at its current time." };
    d.set_note(format!("{route}\n{when} {action}").into());
    let frame = g.open_modal(&d, parent(g).as_ref());
    let (o, occ) = (o.clone(), occ.clone());
    d.on_accepted(on(g, &d, &frame, move |g, d, frame| {
        let read = |text: slint::SharedString| DateTime::strptime("%Y-%m-%d %H:%M", text.trim()).ok().and_then(|t| Tz::LOCAL.strict(t));
        let (Some(start), Some(end)) = (read(d.get_start()), read(d.get_end())) else {
            return g.alert_in(Some(frame), "Use times like 2026-12-10 15:00", "");
        };
        if end <= start { return g.alert_in(Some(frame), "Choose an end after the start.", ""); }
        let Some(c) = feed::calendar(g, o.calendar) else { return };
        let (cfg, paths, o, occ, text) = (g.cfg(), g.paths.clone(), o.clone(), occ.clone(), d.get_comment().to_string());
        frame.close();
        let instance = occ.instance.filter(|_| occ.recurring);
        jobs::run(g, "Proposing", move || {
            block_on(invite::propose(&cfg, &paths, &o, &c, &occ.uid, instance, occ.end - occ.start, start, end, &text)).map_err(|e| format!("{e:#}"))
        });
    }));
}

/// Pass an invitation on to someone else.
pub fn delegate(g: &Gui, o: &Object, occ: &Occurrence, route: &str, graph: bool) {
    let Ok(d) = ui::DelegateDialog::new() else { return };
    crate::addresses!(crate::ui::calendar, g, &d);
    let what = if occ.recurring { "the entire series" } else { "this invitation" };
    let note = if graph { format!("Microsoft 365 forwards {what}. This does not delegate your response.") }
        else { format!("Delegate {what}. The delegate gets the invitation and the organizer gets a delegation notice.") };
    d.set_heading(if graph { "Forward Invitation" } else { "Delegate" }.into());
    d.set_note(format!("{route}\n{note}").into());
    let frame = g.open_modal(&d, parent(g).as_ref());
    let o = o.clone();
    d.on_accepted(on(g, &d, &frame, move |g, d, frame| {
        let list = parse_addrs(&d.get_to());
        let [to] = list.as_slice() else { return g.alert_in(Some(frame), "Enter one recipient address.", "") };
        let Some(c) = feed::calendar(g, o.calendar) else { return };
        let (cfg, paths, o, to, text) = (g.cfg(), g.paths.clone(), o.clone(), to.clone(), d.get_comment().to_string());
        frame.close();
        jobs::run(g, "Delegating", move || block_on(invite::delegate(&cfg, &paths, &o, &c, &to, &text)).map_err(|e| format!("{e:#}")));
    }));
}

/// Host, warnings and full address of a link, before it opens.
pub fn link(g: &Gui, parent: &Rc<Frame>, label: &str, uri: &str) {
    let Ok(d) = ui::LinkDialog::new() else { return };
    let link = thurn_render::links::inspect(0, label, uri);
    d.set_host(if link.host.is_empty() { "No web host" } else { &link.host }.into());
    d.set_warnings(strings(link.warnings.iter().cloned()));
    if !link.text.is_empty() && link.text != link.target { d.set_link_text(thurn_base::terminal_text(&link.text, false).as_ref().into()); }
    d.set_target((&link.target).into());
    if !link.wrappers.is_empty() { d.set_unwrapped(format!("Unwrapped from {}", link.wrappers.join(", ")).into()); }
    let web = link.target.split_once("://").is_some_and(|(scheme, rest)| (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")) && !rest.is_empty());
    if web && !link.host.is_empty() { d.set_open_label(if link.warnings.is_empty() { "Open Link" } else { "Open Link…" }.into()); }
    let frame = g.open_modal(&d, Some(parent));
    let target = link.target.clone();
    d.on_copy(move || crate::clipboard::copy_text(&target));
    d.on_open(on(g, &d, &frame, move |g, _, frame| {
        let target = link.target.clone();
        if link.warnings.is_empty() { return g.open_link_in(Some(frame), &target); }
        let (gui, parent) = (g.weak(), Rc::downgrade(frame));
        g.confirm_in(Some(frame), &format!("Open a link to {}?", link.host), &link.warnings.join("\n"), "Open Link", move || {
            if let Some(g) = gui.upgrade() { g.open_link_in(parent.upgrade().as_ref(), &target); }
        });
    }));
}

/// `local` offers this computer only.
pub fn new_collection(g: &Gui, local: bool, kind: CollectionKind) {
    let Ok(d) = ui::NewCollection::new() else { return };
    fields(&d);
    let cfg = g.cfg();
    let task = kind == CollectionKind::Tasks;
    let mut accounts: Vec<String> = if local { vec![] } else {
        cal::accounts(&cfg).into_iter().filter(|a| cal::supports_creation(a, kind)).map(|a| a.name).collect()
    };
    accounts.push(LOCAL_PIM.to_owned());
    d.set_task(task);
    d.set_places(strings(accounts.iter().map(|a| g.account_label(a))));
    d.set_tint(feed::parse_colour(palette(g.calendar.cals.borrow().len())));
    let frame = g.open_modal(&d, parent(g).as_ref());
    // Write locations of the chosen account. None is the only one, empty is not known yet.
    // A missing choice must never send a create to a different home.
    let homes: Rc<RefCell<Vec<Option<String>>>> = Rc::default();
    let find = {
        let (homes, accounts, cfg, paths, asked, d) = (homes.clone(), accounts.clone(), cfg.clone(), g.paths.clone(), Rc::new(Cell::new(0)), d.as_weak());
        move || {
            let Some(w) = d.upgrade() else { return };
            let ask = asked.get() + 1;
            asked.set(ask);
            homes.borrow_mut().clear();
            w.set_ready(false);
            w.set_target_note("".into());
            w.set_targets(ModelRc::default());
            let Some(key) = accounts.get(w.get_place() as usize) else { return };
            let Ok(account) = cfg.pim_account(key) else { return };
            if key == LOCAL_PIM || graph_calendar::uses_graph(&account) || cal::google_dav(&account)
                || (task && cal::task_service(&account).is_some_and(cal::Service::native_tasks)) {
                homes.borrow_mut().push(None);
                return w.set_ready(true);
            }
            w.set_target_note("Finding writable locations…".into());
            let (homes, paths, asked, d) = (homes.clone(), paths.clone(), asked.clone(), d.clone());
            runtime::spawn(async move {
                let result = work("locations", move || block_on(cal::creation_targets_for(&account, &paths, kind))).await;
                let Some(w) = d.upgrade().filter(|_| asked.get() == ask) else { return };
                let choices = match result {
                    Ok(Ok(v)) if !v.is_empty() => v,
                    Ok(Err(e)) => return w.set_target_note(e.to_string().into()),
                    _ => return w.set_target_note("No writable location found.".into()),
                };
                w.set_target_note("Calendar home or provider account".into());
                let (ids, names): (Vec<_>, Vec<_>) = choices.into_iter().map(|(id, name)| (Some(id), name)).unzip();
                homes.replace(ids);
                w.set_targets(strings(names));
                w.set_target(0);
                w.set_ready(true);
            });
        }
    };
    find();
    d.on_place_changed(find);
    d.on_name_edited(on(g, &d, &frame, |_, d, _| d.set_blank(d.get_name().trim().is_empty())));
    d.on_accepted(on(g, &d, &frame, move |g, d, frame| {
        let (Some(home), Some(key)) = (homes.borrow().get(d.get_target().max(0) as usize).cloned(), accounts.get(d.get_place() as usize)) else { return };
        let Ok(account) = cfg.pim_account(key) else { return };
        let (paths, name, colour) = (g.paths.clone(), d.get_name().trim().to_owned(), hex(d.get_tint()));
        frame.close();
        let created = Arc::new(OnceLock::new());
        let list = created.clone();
        jobs::run_then(g, "Creating collection", move |g| if task && let Some(id) = list.get() { tasks::show_tasks_list(g, *id); }, move || {
            block_on(cal::create_collection(&account, &paths, kind, home.as_deref(), &name, &colour)).map(|c| {
                let _ = created.set(c.task_list_id());
                format!("Created {} · {}", c.name, c.contents())
            }).map_err(|e| format!("{e:#}"))
        });
    }));
}

pub fn new_subscription(g: &Gui) {
    let Ok(d) = ui::NewSubscription::new() else { return };
    fields(&d);
    d.set_tint(feed::parse_colour(palette(g.calendar.cals.borrow().len())));
    let frame = g.open_modal(&d, parent(g).as_ref());
    d.on_url_edited(on(g, &d, &frame, |_, d, _| d.set_blank(d.get_url().trim().is_empty())));
    d.on_accepted(on(g, &d, &frame, |g, d, frame| {
        let url = d.get_url().trim().to_owned();
        if url.is_empty() { return; }
        let mut name = d.get_name().trim().to_owned();
        if name.is_empty() { name = url.rsplit('/').next().unwrap_or("Subscription").trim_end_matches(".ics").to_owned(); }
        let refresh = ["1h", "1d", "7d"][d.get_refresh() as usize];
        let (paths, colour) = (g.paths.clone(), hex(d.get_tint()));
        frame.close();
        jobs::run_config(g, "Subscribing", move || {
            let cfg = accounts::add_subscription(&paths.config_file, &name, &url, Some(&colour), Some(refresh)).map_err(|e| format!("{e:#}"))?;
            block_on(cal::sync_subscriptions(&cfg, &paths, true)).map(|_| format!("Subscribed to {name}")).map_err(|e| format!("{e:#}"))
        });
    }));
}
