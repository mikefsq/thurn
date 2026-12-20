//! Command-line calendar and task management.

use anyhow::{Context, Result, anyhow, bail};
use jiff::{SignedDuration, civil::{DateTime, Time}};
use thurn_core::Paths;
use thurn_core::calendar::{self, Calendar, Edit, Repeat, Tz};
use thurn_core::config::Config;
use thurn_core::send::block_on;
use thurn_core::store::Store;

use crate::accounts_ui::parse_args;
use crate::terminal::{eprintln, println};

/// "2026-12-03 14:00" or "2026-12-03T14:00" or "2026-12-03".
fn parse_time(s: &str) -> Result<DateTime> {
    calendar::input::typed_datetime(s, Tz::LOCAL.now().date()).ok_or_else(|| anyhow!("{s}: give a date like 2026-12-03 or 2026-12-03 14:00"))
}

fn pick(cfg: &Config, paths: &Paths, name: Option<&str>) -> Result<Calendar> {
    let mut cals = calendar::visible_calendars(&Store::open(paths)?, cfg)?.into_iter().filter(|c| (c.can_add() && c.has_events()) || name.is_some());
    match name {
        Some(n) => crate::select::one_calendar(cfg, cals, n),
        None => cals.next().ok_or_else(|| anyhow!("Create a calendar with thurn-cli calendar new-local NAME or sync a calendar account.")),
    }
}

type InviteVerb = fn(crate::Profile, &[String]) -> Result<()>;

fn invite_verb(command: &str) -> Option<InviteVerb> {
    use crate::invite_cli::*;
    Some(match command {
        "invite" => organize,
        "answer" => answer,
        "propose" => propose,
        "delegate" => delegate,
        "busy" => busy,
        "activity" => activity,
        "elsewhere" => elsewhere,
        "cancel" => cancel,
        "auto-apply" => auto_apply,
        _ => return None,
    })
}

#[test]
fn calendar_dispatch_routes_invite_verbs() {
    for verb in ["invite", "answer", "propose", "delegate", "busy", "activity", "elsewhere", "cancel", "auto-apply"] {
        assert!(invite_verb(verb).is_some(), "{verb}");
    }
    for verb in ["add", "agenda", "sync", "tasks"] { assert!(invite_verb(verb).is_none()); }
}

pub fn dispatch(profile: crate::Profile, args: &[String]) -> Result<()> {
    let command = args.first().map(String::as_str);
    let tail = args.get(1..).unwrap_or_default();
    if let Some(handler) = command.and_then(invite_verb) { return handler(profile, tail); }
    let parse = |values: &[&str], switches: &[&str], min: usize, max| -> Result<_> {
        let opts = parse_args(tail, values, switches, max)?;
        if opts.positional.len() < min { return Err(crate::usage("calendar")); }
        Ok(opts)
    };
    let opts = match command {
        None | Some("sync") => parse(&[], &["force"], 0, 1)?,
        Some("sharing") => parse(&[], &[], 2, 2)?,
        Some("browse") => parse(&[], &[], 1, 1)?,
        Some("show") => parse(&["calendar"], &[], 1, 1)?,
        Some("tasks") => parse(&[], &["all"], 0, 0)?,
        Some("task-add") => parse(&["calendar", "due"], &[], 1, 1)?,
        Some("task-done") => parse(&["calendar"], &["undo"], 1, 1)?,
        Some("import") => parse(&["calendar"], &[], 1, 1)?,
        Some("export") => parse(&[], &[], 1, 2)?,
        Some("subscribe") => parse(&["color", "refresh"], &[], 2, 2)?,
        Some("unsubscribe" | "delete-calendar") => parse(&[], &[], 1, 1)?,
        Some("new-local") => parse(&["color"], &[], 1, 1)?,
        Some("new-calendar") => parse(&["color"], &[], 2, 2)?,
        Some("agenda") => parse(&["tz"], &["alerts"], 0, 2)?,
        Some("add") => parse(&["alert", "calendar", "location", "repeat", "tz"], &["all-day"], 2, 3)?,
        Some("edit") => parse(&["title", "location", "alert", "on", "following"], &["overwrite"], 1, 1)?,
        Some("move") => parse(&["to"], &["overwrite"], 1, 1)?,
        Some("delete") => parse(&["on", "following"], &["overwrite"], 1, 1)?,
        Some("list") => parse(&[], &[], 0, 0)?,
        _ => return Err(crate::usage("calendar")),
    };
    let p = &opts.positional;
    if opts.flags.contains_key("on") && opts.flags.contains_key("following") {
        return Err(crate::UsageError("choose either --on or --following".into()).into());
    }
    for key in ["on", "following"] {
        if let Some(day) = opts.get(key) && parse_time(&day).is_err() {
            return Err(crate::UsageError(format!("--{key} 2026-12-14")).into());
        }
    }
    if command == Some("move") && !opts.flags.contains_key("to") {
        return Err(crate::UsageError("--to CALENDAR".into()).into());
    }
    let (ref cfg, ref paths) = profile.settings(matches!(command, Some("new-local" | "subscribe")))?;
    match command {
        Some("sharing") => {
            let a = cfg.pim_account(cfg.account_key(opts.arg(0, "calendar account")?)?)?;
            let name = opts.arg(1, "calendar name")?;
            let cals = calendar::visible_calendars(&Store::open(paths)?, cfg)?;
            let cal = crate::select::one_calendar(cfg, cals.into_iter().filter(|c| c.account == a.name), name)?;
            let list = block_on(calendar::sharing(&a, paths, &cal))?;
            let access = calendar::Details { rights: list.rights, ..Default::default() };
            println!("Account {} · Your access · {}", list.owner, access.access_label());
            if !list.listed { println!("Sharing list unavailable"); }
            else if list.people.is_empty() { println!("No other grants reported"); }
            for person in list.people {
                let email = if person.email.is_empty() { String::new() } else { format!(" <{}>", person.email) };
                println!("{}{email} · {}{}{}", person.name, person.access.label(),
                    if person.can_reshare { " · Can share" } else { "" },
                    if person.can_delete { " · Can delete calendar" } else { "" });
            }
            Ok(())
        }
        Some("browse") => {
            let a = cfg.pim_account(cfg.account_key(opts.arg(0, "calendar account")?)?)?;
            for c in block_on(calendar::browse(&a, paths))? {
                println!("{} [{}] {} · {}", c.name, c.owner, if c.subscribed { "subscribed" } else { "available" },
                    c.details.access_label());
            }
            Ok(())
        }
        None | Some("sync") => {
            let mut accts = calendar::accounts(cfg);
            if let Some(key) = p.first() {
                let selected = cfg.pim_account(cfg.account_key(key)?)?;
                accts.retain(|a| a.name == selected.name);
                anyhow::ensure!(!accts.is_empty(), "Calendars are disabled for this account");
            }
            if accts.is_empty() && cfg.subscriptions.is_empty() && calendar::visible_calendars(&Store::open(paths)?, cfg)?.is_empty() {
                bail!("no account has calendars turned on (Account Settings → Calendar, or [account.cal]), and no subscriptions");
            }
            let mut failed = false;
            if p.is_empty() && !cfg.subscriptions.is_empty() {
                match block_on(calendar::sync_subscriptions(cfg, paths, opts.has("force"))) {
                    Ok(n) => println!("subscriptions: {n} changed"),
                    Err(e) => {
                        failed = true;
                        eprintln!("subscriptions: {e:#}");
                    }
                }
            }
            for a in accts {
                match block_on(calendar::sync(&a, paths)) {
                    Ok(sync) => println!("{}: {sync}", a.label()),
                    Err(e) => {
                        failed = true;
                        eprintln!("{}: {e:#}", a.label());
                    }
                }
            }
            let store = Store::open(paths)?;
            let cals = calendar::visible_calendars(&store, cfg)?;
            println!("{} events in {} calendars", calendar::calendar_objects(&store, &cals)?.len(), cals.len());
            if failed { bail!("some calendars did not sync") } else { Ok(()) }
        }
        Some("list") => {
            for c in calendar::visible_calendars(&Store::open(paths)?, cfg)? {
                let ro = if c.readonly { " (read only)" } else { "" };
                let acct = if c.is_subscription() { "subscription" } else { cfg.account_label(&c.account) };
                let remote = c.remote_label().map(|s| format!(" · {s}")).unwrap_or_default();
                let default = if c.details.default_calendar == Some(true) { " (account default)" } else { "" };
                println!("{} [{acct}{remote}]{ro}{default} {}", c.name, c.url);
            }
            Ok(())
        }
        Some("show") => {
            let key = opts.arg(0, "title, UID or resource URL")?;
            let store = Store::open(paths)?;
            let mut cals = calendar::visible_calendars(&store, cfg)?;
            if let Some(name) = opts.get("calendar") {
                cals = vec![crate::select::one_calendar(cfg, cals, &name)?];
            }
            let mut matches = calendar::lookup(&store, &cals, calendar::Lookup::Key(key))?.into_iter();
            let record = matches.next().context("no matching event or task")?;
            anyhow::ensure!(matches.next().is_none(), "multiple records match; use a UID, resource URL or --calendar ACCOUNT/NAME");
            crate::terminal::export(&record.ical.to_string());
            Ok(())
        }
        Some("tasks") => {
            let store = Store::open(paths)?;
            let cals = calendar::visible_calendars(&store, cfg)?;
            let all = opts.has("all");
            for t in calendar::tasks(&cals, &calendar::lookup(&store, &cals, calendar::Lookup::Tasks)?).into_iter().filter(|t| all || !(t.done || t.cancelled)) {
                let list = cals.iter().find(|c| c.id == t.calendar).map(|c| c.name.as_str()).unwrap_or("");
                let due = match t.due() {
                    Some(d) if t.due_has_time() => format!(" (due {})", d.strftime("%a %Y-%m-%d %H:%M")),
                    Some(d) => format!(" (due {})", d.strftime("%a %Y-%m-%d")),
                    None => String::new(),
                };
                println!("[{}] {}{due} [{list}]", if t.cancelled { "cancelled" } else if t.done { "x" } else { " " }, t.summary);
            }
            Ok(())
        }
        Some("task-add") => {
            let title = &p[0];
            let due = opts.get("due").map(|d| parse_time(&d).map(|t| t.date())).transpose()?;
            let store = Store::open(paths)?;
            let lists: Vec<Calendar> = calendar::visible_calendars(&store, cfg)?.into_iter().filter(|c| c.can_create_task()).collect();
            let cal = match opts.get("calendar") {
                Some(n) => crate::select::one_calendar(cfg, lists, &n)?,
                None => lists.into_iter().next().ok_or_else(|| anyhow!("no calendar here takes tasks"))?,
            };
            block_on(calendar::create_task(&cfg.pim_account(&cal.account)?, paths, &cal, title, due))?;
            println!("added task {title} to {}", cal.name);
            Ok(())
        }
        Some("task-done") => {
            let title = &p[0];
            let store = Store::open(paths)?;
            let mut cals = calendar::visible_calendars(&store, cfg)?;
            if let Some(name) = opts.get("calendar") {
                cals = vec![crate::select::one_calendar(cfg, cals, &name)?];
            }
            let objs = calendar::lookup(&store, &cals, calendar::Lookup::Tasks)?;
            let mut matches = calendar::tasks(&cals, &objs).into_iter().filter(|t| t.summary.eq_ignore_ascii_case(title));
            let t = matches.next().ok_or_else(|| anyhow!("no task called {title:?}"))?;
            anyhow::ensure!(matches.next().is_none(), "Multiple tasks called {title:?}. Use --calendar ACCOUNT/NAME or select the task in Calendar.");
            let cal = cals.iter().find(|c| c.id == t.calendar).ok_or_else(|| anyhow!("its list is gone; sync"))?;
            let undo = opts.has("undo");
            block_on(calendar::change_task(&cfg.pim_account(&cal.account)?, paths, cal, &t, calendar::TaskChange::SetDone(!undo)))?;
            println!("{} {title}", if undo { "reopened" } else { "done:" });
            Ok(())
        }
        Some("import") => {
            let file = &p[0];
            let text = std::fs::read_to_string(file)?;
            let cal = pick(cfg, paths, opts.get("calendar").or(cfg.calendar.default_calendar.clone()).as_deref())?;
            let n = block_on(calendar::import_ics(cfg, paths, &cal, &text))?;
            println!("imported {n} {} into {}", if cal.is_local() { "items" } else { "events" }, cal.name);
            Ok(())
        }
        Some("export") => {
            let cal = pick(cfg, paths, Some(&p[0]))?;
            let text = calendar::export_ics(&Store::open(paths)?, &cal)?;
            match p.get(1) {
                Some(f) => {
                    std::fs::write(f, &text)?;
                    println!("wrote {} to {f}", cal.name);
                }
                None => crate::terminal::export(&text),
            }
            Ok(())
        }
        Some("subscribe") => {
            let (Some(name), Some(url)) = (p.first(), p.get(1)) else { return Err(crate::usage("calendar")) };
            thurn_core::accounts::add_subscription(&paths.config_file, name, url, opts.get("color").as_deref(), opts.get("refresh").as_deref())?;
            let cfg = Config::load(&paths.config_file)?;
            let n = block_on(calendar::sync_subscriptions(&cfg, paths, true))?;
            println!("subscribed to {name} ({n} fetched)");
            Ok(())
        }
        Some("unsubscribe") => {
            let name = &p[0];
            let cfg = thurn_core::accounts::remove_subscription(&paths.config_file, name)?;
            block_on(calendar::sync_subscriptions(&cfg, paths, false))?;
            println!("unsubscribed from {name}");
            Ok(())
        }
        Some("new-local") => {
            let name = opts.arg(0, "calendar name")?;
            let acct = cfg.pim_account(thurn_core::config::LOCAL_PIM)?;
            block_on(calendar::create_calendar(&acct, paths, name, opts.get("color").as_deref().unwrap_or("")))?;
            println!("Created local calendar {name}");
            Ok(())
        }
        Some("new-calendar") => {
            let (Some(acct), Some(name)) = (p.first(), p.get(1)) else { return Err(crate::usage("calendar")) };
            block_on(calendar::create_calendar(&cfg.pim_account(cfg.account_key(acct)?)?, paths, name, opts.get("color").as_deref().unwrap_or("")))?;
            println!("made calendar {name}");
            Ok(())
        }
        Some("delete-calendar") => {
            let name = &p[0];
            let c = pick(cfg, paths, Some(name))?;
            block_on(calendar::delete_calendar(&cfg.pim_account(&c.account)?, paths, &c))?;
            println!("deleted calendar {name}");
            Ok(())
        }
        Some("agenda") => {
            let tz = opts.get("tz").map(|z| calendar::zone(&z)).unwrap_or(Tz::LOCAL);
            let from = match p.first() {
                Some(d) => parse_time(d)?.date(),
                None => tz.now().date(),
            };
            let days = match p.get(1) {
                Some(d) => d.parse::<i64>().ok().filter(|&n| n > 0).ok_or_else(|| anyhow!("days must be a positive integer"))?,
                None => 7,
            };
            let store = Store::open(paths)?;
            let cals = calendar::visible_calendars(&store, cfg)?;
            let start = calendar::midnight(tz, from);
            let end = jiff::Span::new().try_days(days).and_then(|span| from.checked_add(span)).map_err(|_| anyhow!("end date is out of range"))?;
            let end = calendar::midnight(tz, end);
            let objs = calendar::lookup(&store, &cals, calendar::Lookup::Range(start, end))?;
            for o in calendar::occurrences(&objs, start, end) {
                let cal = cals.iter().find(|c| c.id == o.calendar).map(|c| c.name.as_str()).unwrap_or("");
                let when = if o.all_day {
                    let last = o.end.date().yesterday().unwrap_or(o.start.date());
                    if last > o.start.date() { format!("{} – {}", o.start.strftime("%a %Y-%m-%d"), last.strftime("%a %Y-%m-%d")) } else { format!("{} all day", o.start.strftime("%a %Y-%m-%d")) }
                } else {
                    format!("{} {}–{}", o.start.strftime("%a %Y-%m-%d"), o.start.strftime("%H:%M"), o.end.strftime("%H:%M"))
                };
                let rep = if o.recurring { " (repeats)" } else { "" };
                let rep = match o.alert {
                    Some(m) if opts.has("alerts") => format!("{rep} [alert {m} min]"),
                    _ => rep.to_string(),
                };
                let at = if o.location.is_empty() { String::new() } else { format!(" @ {}", o.location) };
                println!("{when}  {}{at}{rep} [{cal}]", o.summary);
            }
            Ok(())
        }
        Some("add") => {
            let title = &p[0];
            let start = parse_time(&p[1])?;
            let all_day = opts.has("all-day");
            let end = match p.get(2) {
                Some(e) => parse_time(e)?,
                None if all_day => start,
                None => start + SignedDuration::from_mins(cfg.calendar.default_minutes.unwrap_or(60)),
            };
            let repeat = match opts.get("repeat").as_deref() {
                None | Some("never") => Repeat::Never,
                Some("daily") => Repeat::Daily,
                Some("weekly") => Repeat::Weekly,
                Some("monthly") => Repeat::Monthly,
                Some("yearly") => Repeat::Yearly,
                Some(x) if x.to_ascii_uppercase().starts_with("FREQ=") => Repeat::Custom(x.to_ascii_uppercase()),
                Some(x) => bail!("--repeat {x}: never, daily, weekly, monthly, yearly, or a rule like FREQ=WEEKLY;BYDAY=MO,WE"),
            };
            let cal = pick(cfg, paths, opts.get("calendar").or(cfg.calendar.default_calendar.clone()).as_deref())?;
            let acct = &cfg.pim_account(&cal.account)?;
            let alert = match opts.get("alert") {
                Some(m) => calendar::Alert::Before(m.parse().map_err(|_| anyhow!("--alert MINUTES (before the start)"))?),
                None => cfg.calendar.default_alert.map(calendar::Alert::Before).unwrap_or(calendar::Alert::None),
            };
            let e = Edit { summary: title.clone(), location: opts.get("location").unwrap_or_default(), description: String::new(), all_day, start, end, repeat, tz: opts.get("tz"), alert, ..Default::default() };
            let url = block_on(calendar::create(acct, paths, &cal, &e))?;
            println!("added {title} to {}", cal.name);
            println!("{url}");
            Ok(())
        }
        Some("edit") => {
            // Calendar edits target the series unless an occurrence is explicitly selected.
            let title = &p[0];
            let (mut object, calendar) = crate::invite_cli::event(cfg, paths, title)?;
            object.graph.overwrite = opts.has("overwrite");
            let (o, cal) = (&object, &calendar);
            let uid = o.ical.children_named("VEVENT").find(|ev| ev.text("SUMMARY").eq_ignore_ascii_case(title))
                .context("event not found")?.text("UID");
            let master = calendar::series_master(o, &uid, Tz::LOCAL).context("event has no start")?;
            let occ = if let Some(day) = opts.get("following").or_else(|| opts.get("on")) {
                crate::invite_cli::recurring_on(o, Some(&uid), parse_time(&day)?.date())?
            } else { master };
            let zone = occ.tzid.as_deref().map(calendar::zone).unwrap_or(Tz::LOCAL);
            if !cal.can_update() {
                bail!("{} is read only", cal.name);
            }
            let e = Edit {
                summary: opts.get("title").unwrap_or(occ.summary.clone()),
                location: opts.get("location").unwrap_or(occ.location.clone()),
                description: occ.description.clone(),
                all_day: occ.all_day,
                start: if occ.all_day { occ.start.datetime() } else { occ.start.in_zone(zone).datetime() },
                end: if occ.all_day { occ.end.date().yesterday().unwrap_or(occ.start.date()).to_datetime(Time::MIN) } else { occ.end.in_zone(zone).datetime() },
                repeat: Repeat::Keep,
                tz: occ.tzid.clone(),
                alert: match opts.get("alert") {
                    Some(m) if m == "none" => calendar::Alert::None,
                    Some(m) => calendar::Alert::Before(m.parse().map_err(|_| anyhow!("--alert MINUTES or none"))?),
                    None => calendar::Alert::Keep,
                },
                ..Default::default()
            };
            if let Some(day) = opts.get("on") {
                block_on(calendar::update_one(&cfg.pim_account(&cal.account)?, paths, cal, o, &occ, &e))?;
                println!("saved {} on {day}", e.summary);
                return Ok(());
            }
            if let Some(day) = opts.get("following") {
                block_on(calendar::update_following(&cfg.pim_account(&cal.account)?, paths, cal, o, &occ, &e))?;
                println!("saved {} from {day} on", e.summary);
                return Ok(());
            }
            block_on(calendar::update(&cfg.pim_account(&cal.account)?, paths, cal, o, &occ.uid, &e))?;
            println!("saved {}", e.summary);
            Ok(())
        }
        Some("move") => {
            let title = &p[0];
            let to = pick(cfg, paths, Some(&opts.flags["to"]))?;
            let (mut o, from) = crate::invite_cli::event(cfg, paths, title)?;
            o.graph.overwrite = opts.has("overwrite");
            let uid = o.ical.children_named("VEVENT").next().map(|e| e.text("UID")).unwrap_or_default();
            block_on(calendar::move_to(&cfg.pim_account(&from.account)?, &cfg.pim_account(&to.account)?, paths, &from, &to, &o, &uid, None))?;
            println!("moved {title} to {}", to.name);
            Ok(())
        }
        Some("delete") => {
            let title = &p[0];
            let (mut o, cal) = crate::invite_cli::event(cfg, paths, title)?;
            o.graph.overwrite = opts.has("overwrite");
            if let Some(day) = opts.get("following").or_else(|| opts.get("on")) {
                let uid = o.ical.master_or_first().map(|e| e.text("UID"));
                let occ = crate::invite_cli::recurring_on(&o, uid.as_deref(), parse_time(&day)?.date())?;
                let account = cfg.pim_account(&cal.account)?;
                if opts.flags.contains_key("following") {
                    block_on(calendar::end_series(&account, paths, &cal, &o, &occ))?;
                    println!("deleted {title} from {day} on");
                } else {
                    block_on(calendar::delete_one(&account, paths, &cal, &o, &occ))?;
                    println!("deleted {title} on {day}");
                }
                return Ok(());
            }
            block_on(calendar::delete(&cfg.pim_account(&cal.account)?, paths, &cal, &o))?;
            println!("deleted {title}");
            Ok(())
        }
        Some(_) => Err(crate::usage("calendar")),
    }
}
