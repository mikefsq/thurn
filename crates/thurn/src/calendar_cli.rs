//! Command-line calendar and task management.

use anyhow::{Context, Result, anyhow, bail};
use jiff::{SignedDuration, civil::{Date, DateTime, Time}};
use thurn_core::Paths;
use thurn_core::calendar::{self, Calendar, Edit, Repeat, Tz};
use thurn_core::config::Config;
use thurn_core::send::block_on;
use thurn_core::store::Store;

use crate::accounts_ui::parse_args;
use crate::terminal::{eprintln, println};

/// "2026-12-03 14:00" or "2026-12-03T14:00" or "2026-12-03".
fn parse_time(s: &str) -> Result<DateTime> {
    let s = s.replace('T', " ");
    for f in ["%Y-%m-%d %H:%M", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(t) = DateTime::strptime(f, &s) {
            return Ok(t);
        }
    }
    Date::strptime("%Y-%m-%d", &s).map(|d| d.to_datetime(Time::MIN)).map_err(|_| anyhow!("{s}: give a date like 2026-12-03 or 2026-12-03 14:00"))
}

fn pick(cfg: &Config, paths: &Paths, name: Option<&str>) -> Result<Calendar> {
    let cals: Vec<Calendar> = calendar::visible_calendars(&Store::open(paths)?, cfg)?.into_iter().filter(|c| !c.readonly || name.is_some()).collect();
    match name {
        Some(n) => {
            let mut found = cals.into_iter().filter(|c| c.name.eq_ignore_ascii_case(n) || c.url == n);
            let cal = found.next().ok_or_else(|| anyhow!("no calendar {n:?}"))?;
            anyhow::ensure!(found.next().is_none(), "Multiple calendars match {n:?}. Use the URL from calendar list.");
            Ok(cal)
        }
        None => cals.into_iter().next().ok_or_else(|| anyhow!("Create a calendar with thurn-cli calendar new-local NAME or sync a calendar account.")),
    }
}

pub fn run(cfg: &Config, paths: &Paths, args: &[String]) -> Result<()> {
    let command = args.first().map(String::as_str);
    let tail = args.get(1..).unwrap_or_default();
    let opts = match command {
        None | Some("sync") => parse_args(tail, &[], &["force"], 1)?,
        Some("sharing") => parse_args(tail, &[], &[], 2)?,
        Some("browse") => parse_args(tail, &[], &[], 1)?,
        Some("show") => parse_args(tail, &["calendar"], &[], 1)?,
        Some("tasks") => parse_args(tail, &[], &["all"], 0)?,
        Some("task-add") => parse_args(tail, &["calendar", "due"], &[], 1)?,
        Some("task-done") => parse_args(tail, &[], &["undo"], 1)?,
        Some("import") => parse_args(tail, &["calendar"], &[], 1)?,
        Some("export") => parse_args(tail, &[], &[], 2)?,
        Some("subscribe") => parse_args(tail, &["color", "refresh"], &[], 2)?,
        Some("unsubscribe" | "delete-calendar") => parse_args(tail, &[], &[], 1)?,
        Some("new-local") => parse_args(tail, &["color"], &[], 1)?,
        Some("new-calendar") => parse_args(tail, &["color"], &[], 2)?,
        Some("agenda") => parse_args(tail, &["tz"], &["alerts"], 2)?,
        Some("add") => parse_args(tail, &["alert", "calendar", "location", "repeat", "tz"], &["all-day"], 3)?,
        Some("edit") => parse_args(tail, &["title", "location", "alert", "on", "following"], &["overwrite"], 1)?,
        Some("move") => parse_args(tail, &["to"], &["overwrite"], 1)?,
        Some("delete") => parse_args(tail, &["on", "following"], &["overwrite"], 1)?,
        _ => parse_args(tail, &[], &[], 0)?,
    };
    anyhow::ensure!(!(opts.flags.contains_key("on") && opts.flags.contains_key("following")), "choose either --on or --following");
    let p = &opts.positional;
    match command {
        Some("sharing") => {
            let a = cfg.pim_account(cfg.account_key(p.first().context("Give the calendar account")?)?)?;
            let name = p.get(1).context("Give the calendar name")?;
            let mut found = calendar::visible_calendars(&Store::open(paths)?, cfg)?.into_iter()
                .filter(|c| c.account == a.name && (c.name == *name || c.url == *name));
            let cal = found.next().context("Calendar not found")?;
            anyhow::ensure!(found.next().is_none(), "More than one calendar matches. Use its URL.");
            let list = block_on(calendar::sharing(&a, paths, &cal))?;
            println!("Owner {} · {}", list.owner, if list.may_share { "Can share" } else { list.access.label() });
            for person in list.people {
                let email = if person.email.is_empty() { String::new() } else { format!(" <{}>", person.email) };
                println!("{}{email} · {}{}{}", person.name, person.access.label(),
                    if person.can_reshare { " · Can share" } else { "" },
                    if person.can_delete { " · Can delete calendar" } else { "" });
            }
            Ok(())
        }
        Some("browse") => {
            let a = cfg.pim_account(cfg.account_key(p.first().context("Give the calendar account")?)?)?;
            for c in block_on(calendar::browse(&a, paths))? {
                println!("{} [{}] {} {} {}", c.name, c.owner, if c.subscribed { "subscribed" } else { "available" },
                    if c.readonly { "read only" } else { "writable" }, if c.may_share { "can share" } else { "" });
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
                    Ok(n) => println!("{}: {n} changes", a.label()),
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
                println!("{} [{acct}]{ro} {}", c.name, c.url);
            }
            Ok(())
        }
        Some("show") => {
            let key = p.first().context("calendar show needs a title, UID or resource URL")?;
            let store = Store::open(paths)?;
            let mut cals = calendar::visible_calendars(&store, cfg)?;
            if let Some(name) = opts.get("calendar") {
                cals.retain(|c| c.name.eq_ignore_ascii_case(&name) || c.url == name || format!("{}/{}", c.account, c.name) == name || format!("{}/{}", cfg.account_label(&c.account), c.name) == name);
                anyhow::ensure!(!cals.is_empty(), "no calendar {name:?}");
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
            for t in calendar::tasks(&calendar::lookup(&store, &cals, calendar::Lookup::Tasks)?).into_iter().filter(|t| all || !t.done) {
                let list = cals.iter().find(|c| c.id == t.calendar).map(|c| c.name.as_str()).unwrap_or("");
                let due = match t.due {
                    Some(d) if t.due_has_time => format!(" (due {})", d.strftime("%a %Y-%m-%d %H:%M")),
                    Some(d) => format!(" (due {})", d.strftime("%a %Y-%m-%d")),
                    None => String::new(),
                };
                println!("[{}] {}{due} [{list}]", if t.done { "x" } else { " " }, t.summary);
            }
            Ok(())
        }
        Some("task-add") => {
            let title = p.first().ok_or_else(|| anyhow!("{}", crate::USAGE))?;
            let due = opts.get("due").map(|d| parse_time(&d).map(|t| t.date())).transpose()?;
            let store = Store::open(paths)?;
            let lists: Vec<Calendar> = calendar::visible_calendars(&store, cfg)?.into_iter().filter(|c| c.has_tasks() && !c.readonly).collect();
            let cal = match opts.get("calendar") {
                Some(n) => lists.into_iter().find(|c| c.name.eq_ignore_ascii_case(&n)).ok_or_else(|| anyhow!("no task list {n:?}"))?,
                None => lists.into_iter().next().ok_or_else(|| anyhow!("no calendar here takes tasks"))?,
            };
            block_on(calendar::create_task(&cfg.pim_account(&cal.account)?, paths, &cal, title, due))?;
            println!("added task {title} to {}", cal.name);
            Ok(())
        }
        Some("task-done") => {
            let title = p.first().ok_or_else(|| anyhow!("{}", crate::USAGE))?;
            let store = Store::open(paths)?;
            let cals = calendar::visible_calendars(&store, cfg)?;
            let objs = calendar::lookup(&store, &cals, calendar::Lookup::Tasks)?;
            let t = calendar::tasks(&objs).into_iter().find(|t| t.summary.eq_ignore_ascii_case(title)).ok_or_else(|| anyhow!("no task called {title:?}"))?;
            let o = objs.iter().find(|o| o.calendar == t.calendar && o.url == t.url).ok_or_else(|| anyhow!("its list is gone; sync"))?;
            let cal = cals.iter().find(|c| c.id == t.calendar).ok_or_else(|| anyhow!("its list is gone; sync"))?;
            let undo = opts.has("undo");
            block_on(calendar::set_task_done(&cfg.pim_account(&cal.account)?, paths, cal, o, &t.uid, !undo))?;
            println!("{} {title}", if undo { "reopened" } else { "done:" });
            Ok(())
        }
        Some("import") => {
            let file = p.first().ok_or_else(|| anyhow!("{}", crate::USAGE))?;
            let text = std::fs::read_to_string(file)?;
            let cal = pick(cfg, paths, opts.get("calendar").or(cfg.calendar.default_calendar.clone()).as_deref())?;
            let n = block_on(calendar::import_ics(cfg, paths, &cal, &text))?;
            println!("imported {n} {} into {}", if cal.is_local() { "items" } else { "events" }, cal.name);
            Ok(())
        }
        Some("export") => {
            let cal = pick(cfg, paths, Some(p.first().ok_or_else(|| anyhow!("{}", crate::USAGE))?))?;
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
            let (Some(name), Some(url)) = (p.first(), p.get(1)) else { bail!("{}", crate::USAGE) };
            thurn_core::accounts::add_subscription(&paths.config_file, name, url, opts.get("color").as_deref(), opts.get("refresh").as_deref())?;
            let cfg = Config::load(&paths.config_file)?;
            let n = block_on(calendar::sync_subscriptions(&cfg, paths, true))?;
            println!("subscribed to {name} ({n} fetched)");
            Ok(())
        }
        Some("unsubscribe") => {
            let name = p.first().ok_or_else(|| anyhow!("{}", crate::USAGE))?;
            let cfg = thurn_core::accounts::remove_subscription(&paths.config_file, name)?;
            block_on(calendar::sync_subscriptions(&cfg, paths, false))?;
            println!("unsubscribed from {name}");
            Ok(())
        }
        Some("new-local") => {
            let name = p.first().context("calendar new-local requires a name")?;
            let acct = cfg.pim_account(thurn_core::config::LOCAL_PIM)?;
            block_on(calendar::create_calendar(&acct, paths, name, opts.get("color").as_deref().unwrap_or("")))?;
            println!("Created local calendar {name}");
            Ok(())
        }
        Some("new-calendar") => {
            let (Some(acct), Some(name)) = (p.first(), p.get(1)) else { bail!("{}", crate::USAGE) };
            block_on(calendar::create_calendar(&cfg.pim_account(cfg.account_key(acct)?)?, paths, name, opts.get("color").as_deref().unwrap_or("")))?;
            println!("made calendar {name}");
            Ok(())
        }
        Some("delete-calendar") => {
            let name = p.first().ok_or_else(|| anyhow!("{}", crate::USAGE))?;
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
            let title = p.first().ok_or_else(|| anyhow!("{}", crate::USAGE))?;
            let start = parse_time(p.get(1).ok_or_else(|| anyhow!("{}", crate::USAGE))?)?;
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
            let title = p.first().ok_or_else(|| anyhow!("{}", crate::USAGE))?;
            let (mut object, calendar) = crate::invite_cli::event(cfg, paths, title)?;
            object.graph.overwrite = opts.has("overwrite");
            let (o, cal) = (&object, &calendar);
            let uid = o.ical.children_named("VEVENT").find(|ev| ev.text("SUMMARY").eq_ignore_ascii_case(title))
                .context("event not found")?.text("UID");
            let master = calendar::series_master(o, &uid, Tz::LOCAL).context("event has no start")?;
            let occ = if let Some(day) = opts.get("following").or_else(|| opts.get("on")) {
                let (start, end) = calendar::day_bounds(Tz::LOCAL, parse_time(&day)?.date())?;
                calendar::occurrences(std::slice::from_ref(o), start, end).into_iter()
                    .find(|x| x.recurring && x.uid == uid).ok_or_else(|| anyhow!("{title:?} doesn't repeat on {day}"))?
            } else { master };
            let zone = occ.tzid.as_deref().map(calendar::zone).unwrap_or(Tz::LOCAL);
            if cal.readonly {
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
            let title = p.first().ok_or_else(|| anyhow!("{}", crate::USAGE))?;
            let to = pick(cfg, paths, Some(&opts.get("to").ok_or_else(|| anyhow!("--to CALENDAR"))?))?;
            let (mut o, from) = crate::invite_cli::event(cfg, paths, title)?;
            o.graph.overwrite = opts.has("overwrite");
            let uid = o.ical.children_named("VEVENT").next().map(|e| e.text("UID")).unwrap_or_default();
            block_on(calendar::move_to(&cfg.pim_account(&from.account)?, &cfg.pim_account(&to.account)?, paths, &from, &to, &o, &uid, None))?;
            println!("moved {title} to {}", to.name);
            Ok(())
        }
        Some("delete") => {
            let title = p.first().ok_or_else(|| anyhow!("{}", crate::USAGE))?;
            let (mut o, cal) = crate::invite_cli::event(cfg, paths, title)?;
            o.graph.overwrite = opts.has("overwrite");
            if cal.readonly {
                bail!("{} is read only", cal.name);
            }
            if let Some(day) = opts.get("following") {
                let d = parse_time(&day)?.date();
                let (start, end) = calendar::day_bounds(Tz::LOCAL, d)?;
                let occ = calendar::occurrences(std::slice::from_ref(&o), start, end)
                    .into_iter()
                    .find(|x| x.recurring)
                    .ok_or_else(|| anyhow!("{title:?} doesn't repeat on {day}"))?;
                block_on(calendar::end_series(&cfg.pim_account(&cal.account)?, paths, &cal, &o, &occ))?;
                println!("deleted {title} from {day} on");
                return Ok(());
            }
            if let Some(day) = opts.get("on") {
                // Limit the edit to the selected recurrence date.
                let d = parse_time(&day)?.date();
                let (start, end) = calendar::day_bounds(Tz::LOCAL, d)?;
                let occ = calendar::occurrences(std::slice::from_ref(&o), start, end)
                    .into_iter()
                    .find(|x| x.recurring)
                    .ok_or_else(|| anyhow!("{title:?} doesn't repeat on {day}"))?;
                block_on(calendar::delete_one(&cfg.pim_account(&cal.account)?, paths, &cal, &o, &occ))?;
                println!("deleted {title} on {day}");
                return Ok(());
            }
            block_on(calendar::delete(&cfg.pim_account(&cal.account)?, paths, &cal, &o))?;
            println!("deleted {title}");
            Ok(())
        }
        Some(x) => bail!("thurn-cli calendar {x}: unknown\n{}", crate::USAGE),
    }
}
