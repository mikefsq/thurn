//! Command-line calendar and task management.

use anyhow::{Context, Result, anyhow, bail};
use jiff::{SignedDuration, civil::{DateTime, Time}};
use thurn_core::Paths;
use thurn_core::calendar::{self, Calendar, CollectionKind, Edit, Repeat, Tz};
use thurn_core::config::Config;
use thurn_core::send::block_on;
use thurn_core::store::Store;

use crate::accounts_ui::parse_args;
use crate::terminal::{eprintln, println};

/// "2026-12-03 14:00" or "2026-12-03T14:00" or "2026-12-03".
fn parse_time(s: &str) -> Result<DateTime> {
    calendar::input::typed_datetime(s, Tz::LOCAL.now().date()).ok_or_else(|| anyhow!("{s}: give a date like 2026-12-03 or 2026-12-03 14:00"))
}

fn task_fields(opts:&crate::accounts_ui::Args, store:&Store, cal:&Calendar) -> Result<calendar::TaskEdit> {
    use calendar::TaskDate;
    let date = |d:String| -> Result<_> { Ok(match d.as_str() {
        "-" => None,
        _ if d.len() == 10 => Some(TaskDate::Day(d.parse()?)),
        _ => Some(TaskDate::Time {local:parse_time(&d)?,zone:None}),
    }) };
    let parent = opts.get("parent").map(|key| -> Result<_> {
        if key == "-" { return Ok(None); }
        let lists = std::slice::from_ref(cal);
        let mut found = calendar::tasks(lists,&calendar::lookup(store,lists,calendar::Lookup::Tasks)?).into_iter()
            .filter(|t| t.binding.uid == key || t.summary.eq_ignore_ascii_case(&key));
        let first = found.next().context("No such parent in this list")?;
        anyhow::ensure!(found.next().is_none(),"Ambiguous parent. Specify its UID.");
        Ok(Some(first.binding))
    }).transpose()?;
    Ok(calendar::TaskEdit {
        title:opts.get("title"), repeat:opts.get("repeat"), notes:opts.get("notes"), parent,
        categories:opts.get("categories").map(|s| if s=="-"{vec![]}else{s.split(',').map(str::to_owned).collect()}),
        reminder:opts.get("reminder").map(|s| if s=="-"{Ok(None)}else{s.parse().map(Some)}).transpose()?,
        priority:opts.get("priority").map(|s| s.parse()).transpose()?,
        order:opts.get("order").map(|s| s.parse()).transpose()?,
        planned:opts.get("planned").map(|s| if s == "-" { Ok(None) } else { s.parse().map(Some) }).transpose()?,
        start:opts.get("start").map(date).transpose()?, deadline:opts.get("due").map(date).transpose()?,
    })
}

fn pick(cfg: &Config, paths: &Paths, name: Option<&str>) -> Result<Calendar> {
    let cals = calendar::visible_calendars(&Store::open(paths)?, cfg)?;
    match name {
        Some(n) => crate::select::one_calendar(cfg, cals, n),
        None => CollectionKind::Events.destination(cfg, &cals).cloned(),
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
        Some("browse") => parse(&["email"], &[], 1, 1)?,
        Some("pause" | "resume") => parse(&[], &[], 1, 1)?,
        Some("join") => parse(&["email"], &[], 2, 2)?,
        Some("leave") => parse(&[], &["confirm"], 2, 2)?,
        Some("show") => parse(&["calendar"], &[], 1, 1)?,
        Some("task-hierarchy") => parse(&[],&["enable","disable"],1,1)?,
        Some("task-queue") => parse(&["discard","show","undo"],&["history"],0,0)?,
        Some("tasks") => parse(&["calendar"], &["all","ids"], 0, 0)?,
        Some("task-add" | "task-edit") => parse(&["calendar", "due","start","planned","notes","parent","order","priority","title","categories","reminder","repeat"], &["offline"], 1, 1)?,
        Some("task-move") => parse(&["calendar","to"],&["offline"],1,1)?,
        Some("task-delete") => parse(&["calendar"],&["offline"],1,1)?,
        Some("task-done") => parse(&["calendar"], &["undo","offline"], 1, 1)?,
        Some("import") => parse(&["calendar"], &[], 1, 1)?,
        Some("export") => parse(&[], &[], 1, 2)?,
        Some("subscribe") => parse(&["color", "refresh"], &[], 2, 2)?,
        Some("unsubscribe" | "homes" | "default-calendar" | "default-task-list" | "provider-default") => parse(&[], &[], 1, 1)?,
        Some("delete-calendar") => parse(&[], &["remove-contents"], 1, 1)?,
        Some("rename-calendar") => parse(&[], &[], 2, 2)?,
        Some("new-local") => parse(&["color"], &["mixed"], 1, 1)?,
        Some("new-task-list") => parse(&["color", "home"], &[], 1, 2)?,
        Some("new-calendar") => parse(&["color", "home"], &[], 2, 2)?,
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
    let (ref cfg, ref paths) = profile.settings(matches!(command, Some("new-local" | "new-task-list" | "subscribe")))?;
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
        Some("homes") => {
            let a = cfg.pim_account(cfg.account_key(&p[0])?)?;
            for (key, label) in block_on(calendar::creation_targets(&a, paths))? {
                println!("{label}  {key}");
            }
            Ok(())
        }
        Some("pause" | "resume") => {
            let store = Store::open(paths)?;
            let cal = crate::select::one_calendar(cfg, calendar::calendars(&store)?, &p[0])?;
            let acct = cfg.pim_account(&cal.account)?;
            let resume = command == Some("resume");
            store.set_calendar_sync(&cal, resume)?;
            if resume { block_on(calendar::sync(&acct, paths))?; }
            println!("{} · {} on this device", cal.name, if resume { "Sync enabled" } else { "Sync paused" });
            Ok(())
        }
        Some("leave") => {
            let a = cfg.pim_account(cfg.account_key(&p[0])?)?;
            let cals = calendar::calendars(&Store::open(paths)?)?;
            let c = crate::select::one_calendar(cfg, cals.into_iter().filter(|c| c.account == a.name), &p[1])?;
            anyhow::ensure!(opts.has("confirm"), "Use --confirm to unsubscribe on all devices. A shared account may disappear. Add it again through your provider or Browse.");
            block_on(calendar::change_membership(&a, paths, &c, false))?;
            println!("Unsubscribed from {}", c.name);
            Ok(())
        }
        Some("browse" | "join") => {
            let a = cfg.pim_account(cfg.account_key(opts.arg(0, "calendar account")?)?)?;
            if command == Some("join") && calendar::google_dav(&a) {
                return block_on(calendar::google_membership(&a, paths, &p[1], true));
            }
            let rows = match opts.get("email") {
                Some(email) => block_on(calendar::find_shared(&a, paths, &email))?,
                None => block_on(calendar::browse(&a, paths))?,
            };
            if command == Some("join") {
                let mut found = rows.iter().filter(|c| c.name == p[1] || c.url == p[1]);
                let c = found.next().context("No matching shared calendar")?;
                anyhow::ensure!(found.next().is_none(), "Ambiguous calendar. Use its URL.");
                block_on(calendar::membership(&a, paths, c, true))?;
                println!("Subscribed to {}", c.name);
                return Ok(());
            }
            for c in rows {
                println!("{} [{}] {} · {} · {} · {}", c.name, c.owner, if c.subscribed { "subscribed" } else { "available" },
                    c.contents(), c.details.access_label(), c.url);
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
            let (mut failed, mut tasks_failed) = (false, false);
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
                        match e.downcast_ref::<calendar::TaskSyncFailed>() {
                            Some(tasks) => {
                                tasks_failed = true;
                                if let Some(sync) = tasks.calendars { println!("{}: {sync}", a.label()); }
                            }
                            None => failed = true,
                        }
                        eprintln!("{}: {e:#}", a.label());
                    }
                }
            }
            let store = Store::open(paths)?;
            let cals = calendar::visible_calendars(&store, cfg)?;
            println!("{} events in {} calendars", calendar::calendar_objects(&store, &cals)?.len(), cals.len());
            match (failed, tasks_failed) {
                (true, true) => bail!("some calendars and task lists did not sync"),
                (true, false) => bail!("some calendars did not sync"),
                (false, true) => bail!("some task lists did not sync"),
                (false, false) => Ok(()),
            }
        }
        Some("list") => {
            let store = Store::open(paths)?;
            for c in calendar::configured_calendars(&store,cfg)?.iter().filter(|c| !c.sync_enabled) {
                println!("{} [{}] (sync paused) {}", c.name, cfg.account_label(&c.account), c.url);
            }
            for c in calendar::visible_calendars(&store, cfg)? {
                let ro = if c.readonly { " (read only)" } else { "" };
                let acct = if c.is_subscription() { "subscription" } else { cfg.account_label(&c.account) };
                let remote = c.remote_label().map(|s| format!(" · {s}")).unwrap_or_default();
                let default = if c.details.default_calendar == Some(true) { " (account default)" } else { "" };
                println!("{} [{acct}{remote}]{ro}{default} · {} {}", c.name, c.contents(), c.url);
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
        Some("task-hierarchy")=>{
            anyhow::ensure!(opts.has("enable")!=opts.has("disable"),"Select --enable or --disable");
            let list=pick(cfg,paths,Some(&p[0]))?;
            block_on(calendar::set_task_hierarchy(&cfg.pim_account(&list.account)?,paths,&list,opts.has("enable")))
        }
        Some("task-queue") => {
            let store=Store::open(paths)?;
            anyhow::ensure!(["discard","show","undo","history"].iter().filter(|k|opts.has(k)||opts.get(k).is_some()).count()<=1,"Choose one queue action");
            if let Some(id)=opts.get("discard") { return store.discard_task_operation(&id); }
            if let Some(id)=opts.get("undo"){
                let h=store.task_history()?.into_iter().find(|h|h.id==id).context("No matching confirmed change")?;
                return block_on(calendar::undo_task_change(&cfg.pim_account(&h.account)?,paths,&id));
            }
            if opts.has("history"){
                for h in store.task_history()?{
                    println!("{}  {}  {}  {}",h.id,cfg.account_label(&h.account),h.action(),h.summary());
                }
                return Ok(())
            }
            let ops=store.task_operations(None)?;
            if let Some(id)=opts.get("show"){
                if let Some(h)=store.task_history()?.into_iter().find(|h|h.id==id){
                    println!("{}",h.original.as_deref().or(h.confirmed.as_deref()).unwrap_or_default());
                    return Ok(())
                }
                let op=ops.iter().find(|op|op.id==id).context("Unknown task operation")?;
                println!("{}",op.draft.as_ref().or(op.original.as_ref()).unwrap());
            }else{
                for op in ops {println!("{}  {}  {}  {}  {}",op.id,cfg.account_label(&op.account),op.state,op.action(),op.uid);}
            }
            Ok(())
        }
        Some("tasks") => {
            let store = Store::open(paths)?;
            let cals = calendar::visible_calendars(&store, cfg)?;
            let all = opts.has("all");
            let cals = if let Some(n) = opts.get("calendar") {
                vec![crate::select::one_calendar(cfg, cals.into_iter().filter(|c| c.has_tasks()), &n)?]
            } else { cals };
            for t in calendar::tasks(&cals, &calendar::lookup(&store, &cals, calendar::Lookup::Tasks)?).into_iter().filter(|t| all || !(t.done || t.cancelled)) {
                let list = cals.iter().find(|c| c.id == t.calendar).map(|c| c.name.as_str()).unwrap_or("");
                let due = match t.due() {
                    Some(d) if t.due_has_time() => format!(" (due {})", d.strftime("%a %Y-%m-%d %H:%M")),
                    Some(d) => format!(" (due {})", d.strftime("%a %Y-%m-%d")),
                    None => String::new(),
                };
                let id=if opts.has("ids"){format!("{} ",t.binding.id)}else{String::new()};
                let repeat=t.repeat_rule.as_deref().map(|s|format!(" (repeats {s})")).unwrap_or_default();
                let issue = t.hierarchy_issue.map(|s| format!(" ({s})")).unwrap_or_default();
                let pending = t.pending_action().map(|v| format!("[pending {v}] ")).unwrap_or_default();
                println!("{id}{}[{}] {pending}{}{due}{repeat}{issue} [{list}]", "  ".repeat(t.depth.min(32)), if t.cancelled { "cancelled" } else if t.done { "x" } else { " " }, t.summary);
            }
            Ok(())
        }
        Some("task-add") => {
            let title = &p[0];
            let store = Store::open(paths)?;
            let lists = calendar::visible_calendars(&store, cfg)?;
            let cal = match opts.get("calendar") {
                Some(n) => crate::select::one_calendar(cfg, lists.into_iter().filter(Calendar::can_create_task), &n)?,
                None => CollectionKind::Tasks.destination(cfg, &lists)?.clone(),
            };
            let mut edit = task_fields(&opts,&store,&cal)?;
            edit.title = Some(title.clone());
            let id=block_on(calendar::create_or_queue(&cfg.pim_account(&cal.account)?, paths, &cal, &edit,opts.has("offline")))?;
            if opts.has("offline") && !cal.is_local(){println!("Queued task {id}");return Ok(())}
            println!("added task {title} to {}", cal.name);
            Ok(())
        }
        Some("task-done" | "task-edit" | "task-delete" | "task-move") => {
            let title = &p[0];
            let store = Store::open(paths)?;
            let mut cals = calendar::visible_calendars(&store, cfg)?;
            if let Some(name) = opts.get("calendar") {
                cals = vec![crate::select::one_calendar(cfg, cals, &name)?];
            }
            let objs = calendar::lookup(&store, &cals, calendar::Lookup::Tasks)?;
            let mut matches = calendar::tasks(&cals, &objs).into_iter().filter(|t| t.summary.eq_ignore_ascii_case(title) || &t.binding.uid == title || t.binding.id.to_string()==*title);
            let t = matches.next().ok_or_else(|| anyhow!("no task called {title:?}"))?;
            anyhow::ensure!(matches.next().is_none(), "Multiple tasks called {title:?}. Use --calendar ACCOUNT/NAME or select the task in Calendar.");
            let cal = cals.iter().find(|c| c.id == t.calendar).ok_or_else(|| anyhow!("its list is gone; sync"))?;
            if command==Some("task-move"){
                let dest=pick(cfg,paths,Some(&opts.get("to").context("Choose --to LIST")?))?;
                return block_on(calendar::move_tasks(&cfg.pim_account(&cal.account)?,paths,cal,&dest,&t,opts.has("offline")));
            }
            let account = cfg.pim_account(&cal.account)?;
            let edit=(command==Some("task-edit")).then(||task_fields(&opts,&store,cal)).transpose()?;
            let undo=opts.has("undo");
            let change=if command==Some("task-delete"){calendar::TaskChange::Delete}else{calendar::TaskChange::SetDone(!undo)};
            block_on(calendar::update_task(&account,paths,cal,&t,change,edit.as_ref(),opts.has("offline")))?;
            if opts.has("offline") && !cal.is_local(){println!("Queued change to {title}");}
            else if command==Some("task-done"){println!("{} {title}",if undo{"reopened"}else{"done:"});}
            Ok(())
        }
        Some("import") => {
            let file = &p[0];
            let text = std::fs::read_to_string(file)?;
            let text = thurn_ical::vcalendar::upgrade(&text)?;
            let cal = if opts.get("calendar").is_none() && calendar::parse_ical(&text).is_some_and(|root|
                root.children_named("VEVENT").next().is_none() && root.children_named("VTODO").next().is_some()) {
                let cals = calendar::visible_calendars(&Store::open(paths)?, cfg)?;
                CollectionKind::Tasks.destination(cfg, &cals)?.clone()
            } else { pick(cfg, paths, opts.get("calendar").as_deref())? };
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
        Some("new-local" | "new-calendar" | "new-task-list") => {
            let (key, name) = if p.len() == 1 { (thurn_core::config::LOCAL_PIM, &p[0]) }
                else { (cfg.account_key(&p[0])?, &p[1]) };
            let kind = if command == Some("new-task-list") { CollectionKind::Tasks }
                else if opts.has("mixed") { CollectionKind::Mixed } else { CollectionKind::Events };
            let c = block_on(calendar::create_collection(&cfg.pim_account(key)?, paths, kind,
                opts.get("home").as_deref(), name, opts.get("color").as_deref().unwrap_or("")))?;
            println!("Created {} [{}] · {}", c.name, cfg.account_label(key), c.contents());
            Ok(())
        }
        Some("default-calendar" | "default-task-list" | "provider-default" | "rename-calendar" | "delete-calendar") => {
            let c = pick(cfg, paths, Some(&p[0]))?;
            let acct = cfg.pim_account(&c.account)?;
            match command {
                Some("default-calendar") => CollectionKind::Events.set_default(paths, &c)?,
                Some("default-task-list") => CollectionKind::Tasks.set_default(paths, &c)?,
                Some("provider-default") => block_on(calendar::set_provider_default(&acct, paths, &c))?,
                Some("rename-calendar") => {
                    anyhow::ensure!(!p[1].trim().is_empty(), "Enter a new name");
                    block_on(calendar::set_calendar(&acct, paths, &c, p[1].trim(), ""))?;
                }
                _ => block_on(calendar::delete_calendar(&acct, paths, &c, opts.has("remove-contents")))?,
            }
            println!("{} · {} [{}]", command.unwrap(), c.name, cfg.account_label(&c.account));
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
            let cal = pick(cfg, paths, opts.get("calendar").as_deref())?;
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
