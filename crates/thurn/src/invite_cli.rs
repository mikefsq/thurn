//! Handle incoming invitations and send event invitations from the command line. Replies
//! use the original recipient identity.

use jiff::{SignedDuration, Timestamp, civil::{Date, DateTime}};
use anyhow::{Result, anyhow, bail};
use crate::terminal::println;
use thurn_core::Paths;
use thurn_core::calendar;
use thurn_core::compose::Addr;
use thurn_core::config::Config;
use thurn_core::invite::{self, Invite};
use thurn_core::send::block_on;
use thurn_core::store::Store;

use crate::accounts_ui::parse_args;

/// The invitation in a message (by Message-ID): (message account, raw, invite).
fn load(cfg: &Config, paths: &Paths, msgid: &str, selected: Option<String>) -> Result<(String, Vec<u8>, Invite)> {
    let store = Store::open(paths)?;
    let mid = msgid.trim().trim_start_matches('<').trim_end_matches('>');
    let selected = selected.map(|n| cfg.account_key(&n)).transpose()?;
    let mut copies = Vec::new();
    for account in cfg.accounts.iter().filter(|a| selected.as_ref().is_none_or(|n| *n == a.name)) {
        let messages = store.messages_with_id(&account.name, mid)?;
        if !messages.is_empty() { copies.push((account.name.clone(), messages)); }
    }
    anyhow::ensure!(copies.len() <= 1, "This Message-ID occurs in several accounts. Select one with --account NAME.");
    let (account, messages) = copies.pop().ok_or_else(|| anyhow!("No message with Message-ID {msgid}"))?;
    let mut bytes = None;
    for (id, _) in messages {
        if let Some(raw) = store.load_body(id)? {
            anyhow::ensure!(bytes.as_ref().is_none_or(|(_, prior)| prior == &raw), "Conflicting messages have this Message-ID. Open the message directly.");
            bytes = Some((id, raw));
        }
    }
    let (id, raw) = bytes.ok_or_else(|| anyhow!("Download this message before opening its invitation"))?;
    let mut inv = invite::find(&raw, &account).ok_or_else(|| anyhow!("No calendar invitation in this message"))?;
    inv.check_message(cfg, &store, id);
    Ok((account, raw, inv))
}

fn destination(cfg: &Config, paths: &Paths, inv: &Invite, choice: Option<String>, preferred: Option<String>, allow_new: bool) -> Result<calendar::Calendar> {
    let store = Store::open(paths)?;
    let matches = invite::existing(cfg, &store, &inv.receiving_account, &inv.uid)?;
    let mut calendars: Vec<_> = matches.into_iter().map(|(_, c)| c).collect();
    if allow_new && (calendars.is_empty() || choice.is_some()) {
        calendars = calendar::visible_calendars(&store, cfg)?.into_iter().filter(|c| invite::eligible(cfg, c, &inv.receiving_account)).collect();
        if choice.is_none() && let Some(name) = preferred {
            if let [c] = calendars.iter().filter(|c| c.name == name || format!("{}/{}", c.account, c.name) == name).collect::<Vec<_>>().as_slice() {
                return Ok((*c).clone());
            }
        }
    }
    if let Some(name) = choice {
        calendars.retain(|c| c.name.eq_ignore_ascii_case(&name) || format!("{}/{}", c.account, c.name).eq_ignore_ascii_case(&name) || format!("{}/{}", cfg.account_label(&c.account), c.name).eq_ignore_ascii_case(&name) || c.url == name);
    }
    anyhow::ensure!(calendars.len() <= 1, "Multiple calendars match. Select one with --calendar NAME or --calendar URL.");
    calendars.pop().ok_or_else(|| anyhow!("No matching writable calendar in {}", inv.receiving_account))
}

pub fn run(cfg: &Config, paths: &Paths, args: &[String]) -> Result<()> {
    let flags: &[&str] = match args.first().map(String::as_str) {
        Some("accept" | "maybe" | "decline" | "add") => &["account", "calendar", "comment"],
        Some("take-time" | "keep-time") => &["account", "calendar", "comment"],
        Some("apply") => &["account", "calendar"],
        _ => &["account"],
    };
    let opts = parse_args(args.get(1..).unwrap_or_default(), flags, &[], 1)?;
    let msgid = opts.positional.first().ok_or_else(|| anyhow!("{}", crate::USAGE))?;
    match args.first().map(String::as_str) {
        Some("show") => {
            let (account, raw, inv) = load(cfg, paths, msgid, opts.get("account"))?;
            let (acct, me) = invite::recipient(cfg, &account, &raw, &inv)?;
            println!("{} ({})", inv.summary, inv.method);
            if let Some(s) = inv.start {
                println!("when: {}", s.strftime("%a %Y-%m-%d %H:%M"));
            }
            if let Some(o) = &inv.organizer {
                println!("organizer: {}", o.addr());
            }
            for a in &inv.attendees {
                println!("invited: {} ({})", a.addr(), a.status());
            }
            println!("for you as: {me} [{acct}]");
            let store = Store::open(paths)?;
            for (_, c) in invite::existing(cfg, &store, &account, &inv.uid)? {
                println!("in your calendar: {}", c.name);
            }
            Ok(())
        }
        Some(verb @ ("accept" | "maybe" | "decline" | "add")) => {
            let (account, raw, inv) = load(cfg, paths, msgid, opts.get("account"))?;
            if inv.method != "REQUEST" && inv.method != "PUBLISH" && !inv.method.is_empty() {
                bail!("this is a {} (use thurn-cli invite apply)", inv.method.to_lowercase());
            }
            let (acct, me) = invite::recipient(cfg, &account, &raw, &inv)?;
            let preferred = cfg.account(&acct)?.identity(&me.email).and_then(|i| i.calendar.clone());
            let target = destination(cfg, paths, &inv, opts.get("calendar"), preferred, true)?;
            let ps = match verb {
                "accept" => Some("ACCEPTED"),
                "maybe" => Some("TENTATIVE"),
                "decline" => Some("DECLINED"),
                _ => None,
            };
            let comment = opts.get("comment").unwrap_or_default();
            println!("{}", block_on(invite::accept_into(cfg, paths, &inv, &acct, &me, &target, ps, &comment))?);
            Ok(())
        }
        Some("apply") => {
            let (_, _, inv) = load(cfg, paths, msgid, opts.get("account"))?;
            let calendar = destination(cfg, paths, &inv, opts.get("calendar"), None, false)?.id;
            let msg = match inv.method.as_str() {
                "REPLY" | "CANCEL" => block_on(invite::apply_change(cfg, paths, &inv, calendar, None))?,
                "COUNTER" => bail!("a proposed new time: thurn-cli invite take-time or keep-time"),
                m => bail!("this is a {} (use thurn-cli invite accept/decline)", m.to_lowercase()),
            };
            println!("{msg}");
            Ok(())
        }
        Some(verb @ ("take-time" | "keep-time")) => {
            let (_, _, inv) = load(cfg, paths, msgid, opts.get("account"))?;
            if inv.method != "COUNTER" {
                bail!("this isn't a proposed new time");
            }
            if let Some((who, c)) = invite::proposer(&inv) {
                println!("proposed by {}{}", who.addr(), if c.is_empty() { String::new() } else { format!(": {c}") });
            }
            let calendar = destination(cfg, paths, &inv, opts.get("calendar"), None, false)?.id;
            let msg = if verb == "take-time" {
                block_on(invite::accept_counter(cfg, paths, &inv, calendar))?
            } else {
                block_on(invite::decline_counter(cfg, paths, &inv, calendar, &opts.get("comment").unwrap_or_default()))?
            };
            println!("{msg}");
            Ok(())
        }
        _ => bail!("{}", crate::USAGE),
    }
}

#[test]
fn apply_uses_the_selected_account_and_cancels_only_one_occurrence() -> Result<()> {
    use thurn_core::{config::LOCAL_PIM, store::parse_header};
    let home = tempfile::tempdir()?;
    let paths = Paths { config_file: home.path().join("config.toml"), data_dir: home.path().join("data") };
    let cfg: Config = toml::from_str(&["one", "two"].map(|name| format!(r#"
        [[account]]
        name = "{name}"
        trusted_auth = "test.example"
        identity = [{{address = "{name}@example.org"}}]
        imap = {{host = "localhost", user = "{name}"}}
        auth = {{method = "password"}}
    "#)).concat())?;
    let mut store = Store::open(&paths)?;
    let cal = store.upsert_calendar(LOCAL_PIM, "/local", "Local", "", false, false)?;
    let series = concat!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:weekly\r\nSUMMARY:Weekly\r\n",
        "ORGANIZER:mailto:alice@example.org\r\nDTSTART:20270101T120000Z\r\nDTEND:20270101T130000Z\r\n",
        "RRULE:FREQ=WEEKLY;COUNT=3\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    store.put_event(cal, "weekly.ics", "original", series)?;
    let cancel = series.replace("VERSION:2.0", "VERSION:2.0\r\nMETHOD:CANCEL")
        .replace("RRULE:FREQ=WEEKLY;COUNT=3", "RECURRENCE-ID:20270108T120000Z").replace("20270101T", "20270108T");
    let raw = format!("From: alice@example.org\r\nMessage-ID: <cancel@example.org>\r\nMIME-Version: 1.0\r\nContent-Type: text/calendar; method=CANCEL\r\n\r\n{cancel}");
    let pass = "Authentication-Results: mx.test.example; dmarc=pass header.from=example.org\r\n";
    let fail = "Authentication-Results: mx.test.example; dmarc=fail header.from=example.org\r\n";
    for (account, prefix) in [("one", fail), ("two", "")] {
        let mail = format!("{prefix}{pass}{raw}");
        let folder = store.upsert_folder(account, "INBOX", None, Some("inbox"), true)?;
        store.insert_headers(folder, &[parse_header(1, mail.as_bytes(), Some(1), mail.len() as u32, 0)])?;
        store.store_body(folder, 1, mail.as_bytes())?;
    }
    let mut args = vec!["apply".into(), "cancel@example.org".into()];
    assert!(run(&cfg, &paths, &args).unwrap_err().to_string().contains("--account"));
    args.extend(["--account".into(), "one".into()]);
    assert!(run(&cfg, &paths, &args).unwrap_err().to_string().contains("didn't confirm"));
    assert_eq!(store.events(Some(cal))?[0].data, series);
    *args.last_mut().unwrap() = "two".into();
    run(&cfg, &paths, &args)?;
    let events = store.events(Some(cal))?;
    assert_eq!(events.len(), 1);
    let updated = events[0].data.replace("EXDATE:20270108T120000Z\r\n", "");
    assert_ne!(updated, events[0].data);
    assert_eq!(updated, series);
    Ok(())
}

/// The event called `title`, and its calendar.
pub(crate) fn event(cfg: &Config, paths: &Paths, title: &str) -> Result<(calendar::Object, calendar::Calendar)> {
    let store = Store::open(paths)?;
    let cals = calendar::visible_calendars(&store, cfg)?;
    let mut matches = calendar::lookup(&store, &cals, calendar::Lookup::Title(title))?.into_iter();
    let o = matches.next().ok_or_else(|| anyhow!("no event called {title:?}"))?;
    anyhow::ensure!(matches.next().is_none(), "multiple events are called {title:?}");
    let cal = cals.into_iter().find(|c| c.id == o.calendar).ok_or_else(|| anyhow!("its calendar is gone; sync"))?;
    let uids: Vec<_> = o.ical.children_named("VEVENT").map(|e| e.text("UID")).collect();
    if uids.iter().any(|u| *u != uids[0]) {
        // Report the read-only restriction before checking whether this event is editable.
        anyhow::ensure!(!cal.readonly, "{} is read only", cal.name);
        bail!("{title:?} belongs to a calendar object with several events");
    }
    Ok((o, cal))
}

fn local_time(s: &str) -> Result<Timestamp> {
    let n = DateTime::strptime("%Y-%m-%dT%H:%M", s).or_else(|_| DateTime::strptime("%Y-%m-%d %H:%M", s)).map_err(|_| anyhow!("{s}: use 2026-12-10T15:00"))?;
    calendar::Tz::LOCAL.strict(n).ok_or_else(|| anyhow!("{s} doesn't exist here"))
}

/// Propose a new local start and end time, optionally for one recurrence date.
pub fn propose(cfg: &Config, paths: &Paths, args: &[String]) -> Result<()> {
    let opts = parse_args(args.get(1..).unwrap_or_default(), &["comment", "on"], &[], 3)?;
    let (Some(title), Some(start), Some(end)) = (opts.positional.first(), opts.positional.get(1), opts.positional.get(2)) else { bail!("{}", crate::USAGE) };
    let (o, cal) = event(cfg, paths, title)?;
    let uid = o.ical.children_named("VEVENT").next().map(|e| e.text("UID")).unwrap_or_default();
    let (instance, length) = match opts.get("on") {
        Some(day) => {
            let occ = on_day(&o, &day)?;
            (occ.instance, occ.end - occ.start)
        }
        None => (None, SignedDuration::from_hours(1)),
    };
    let comment = opts.get("comment").unwrap_or_default();
    println!("{}", block_on(invite::propose(cfg, paths, &o, &cal, &uid, instance, length, local_time(start)?, local_time(end)?, &comment))?);
    Ok(())
}

/// Forward an invitation to a delegate and notify the organizer.
pub fn delegate(cfg: &Config, paths: &Paths, args: &[String]) -> Result<()> {
    let opts = parse_args(args.get(1..).unwrap_or_default(), &["comment"], &[], 2)?;
    let (Some(title), Some(to)) = (opts.positional.first(), opts.positional.get(1)) else { bail!("{}", crate::USAGE) };
    let (o, cal) = event(cfg, paths, title)?;
    let to = thurn_core::compose::parse_addrs(to).into_iter().next().ok_or_else(|| anyhow!("{to}: not an address"))?;
    println!("{}", block_on(invite::delegate(cfg, paths, &o, &cal, &to, &opts.get("comment").unwrap_or_default()))?);
    Ok(())
}

/// Request availability for the selected addresses on one day.
pub fn busy(cfg: &Config, paths: &Paths, args: &[String]) -> Result<()> {
    let opts = parse_args(args.get(1..).unwrap_or_default(), &["calendar", "as", "who", "day"], &[], 0)?;
    let name = opts.get("calendar").ok_or_else(|| anyhow!("--calendar NAME (asks its server)"))?;
    let cal = calendar::visible_calendars(&Store::open(paths)?, cfg)?.into_iter().find(|c| c.name.eq_ignore_ascii_case(&name)).ok_or_else(|| anyhow!("no calendar {name:?}"))?;
    let me = opts.get("as").ok_or_else(|| anyhow!("--as ADDRESS (yours)"))?;
    let who: Vec<String> = thurn_core::compose::parse_addrs(&opts.get("who").unwrap_or_default()).into_iter().map(|a| a.email).collect();
    let day = Date::strptime("%Y-%m-%d", &opts.get("day").unwrap_or_default()).map_err(|_| anyhow!("--day 2026-12-10"))?;
    let (from, to) = calendar::day_bounds(calendar::Tz::LOCAL, day)?;
    for (w, b) in block_on(invite::availability(cfg, paths, &cal, &me, &who, from.instant, to.instant))? {
        match b {
            None => println!("{w}: unknown to the server"),
            Some(b) if b.is_empty() => println!("{w}: free"),
            Some(b) => {
                for x in b {
                    println!("{w}: {} {}–{}", x.kind.to_lowercase(), calendar::Tz::LOCAL.display(x.start).strftime("%H:%M"), calendar::Tz::LOCAL.display(x.end).strftime("%H:%M"));
                }
            }
        }
    }
    Ok(())
}

/// Review responses changed on another device and choose whether to notify the organizer.
pub fn elsewhere(cfg: &Config, paths: &Paths, args: &[String]) -> Result<()> {
    let opts = parse_args(args.get(1..).unwrap_or_default(), &[], &[], 2)?;
    let list = invite::answered_elsewhere(cfg, paths)?;
    match (opts.positional.first().map(String::as_str), opts.positional.get(1).and_then(|n| n.parse::<usize>().ok())) {
        (Some("send"), Some(n)) => println!("{}", block_on(invite::send_elsewhere(cfg, paths, list.get(n.wrapping_sub(1)).ok_or_else(|| anyhow!("no {n}"))?))?),
        (Some("keep"), Some(n)) => invite::keep_elsewhere(paths, list.get(n.wrapping_sub(1)).ok_or_else(|| anyhow!("no {n}"))?)?,
        (None, _) => {
            for (i, e) in list.iter().enumerate() {
                println!("{}. {} (was {}; send from {})", i + 1, e.describe(), e.was.to_lowercase(), e.email);
            }
        }
        _ => bail!("{}", crate::USAGE),
    }
    Ok(())
}

/// List pending calendar mail before completed actions. Dismiss by activity number.
pub fn activity(cfg: &Config, paths: &Paths, args: &[String]) -> Result<()> {
    let opts = parse_args(args.get(1..).unwrap_or_default(), &[], &[], 2)?;
    use thurn_core::calendar_activity as act;
    let (answers, arrived) = act::pending(cfg, paths)?;
    if let (Some("dismiss"), Some(n)) = (opts.positional.first().map(String::as_str), opts.positional.get(1).and_then(|n| n.parse::<usize>().ok())) {
        let i = arrived.get(n.wrapping_sub(answers.len() + 1)).ok_or_else(|| anyhow!("no {n} (only arrived mail can be dismissed)"))?;
        return act::dismiss(paths, i);
    }
    let when = |t: i64| thurn_core::format_local(t, "%Y-%m-%d %H:%M");
    println!("Waiting for you:");
    let mut n = 0;
    for e in &answers {
        n += 1;
        println!("{n}. {} (was {}; `thurn-cli calendar elsewhere` to send or keep)", e.describe(), e.was.to_lowercase());
    }
    for i in &arrived {
        n += 1;
        println!("{n}. {}: {} — from {} ({})", act::method_name(&i.inv.method, ""), i.inv.summary, act::from_of(&i.inv), when(i.at));
        for c in &i.changes {
            println!("     {c}");
        }
        for w in &i.warnings {
            println!("     ! {w}");
        }
    }
    if n == 0 {
        println!("  nothing");
    }
    println!();
    println!("History:");
    for r in act::history(paths, 200)? {
        let arrow = if r.direction == "in" { "in " } else { "out" };
        println!("{} {arrow} {}: {} — {} [{}]", when(r.at), r.what(), r.summary, r.outcome, r.people);
        for l in r.detail.lines() {
            println!("     {l}");
        }
    }
    Ok(())
}

/// Run automatic calendar processing only when enabled in configuration.
pub fn auto_apply(cfg: &Config, paths: &Paths) -> Result<()> {
    if !cfg.calendar.auto_apply {
        bail!("set auto_apply = true under [calendar] first");
    }
    for m in block_on(invite::auto_apply(cfg, paths))? {
        println!("{m}");
    }
    Ok(())
}

fn on_day(o: &calendar::Object, day: &str) -> Result<calendar::Occurrence> {
    let d = Date::strptime("%Y-%m-%d", day).map_err(|_| anyhow!("--on 2026-12-14"))?;
    let (start, end) = calendar::day_bounds(calendar::Tz::LOCAL, d)?;
    let occ = calendar::occurrences(std::slice::from_ref(o), start, end)
        .into_iter()
        .find(|x| x.recurring)
        .ok_or_else(|| anyhow!("it doesn't repeat on {day}"))?;
    occ.instance.ok_or_else(|| anyhow!("not part of a series"))?;
    Ok(occ)
}

/// Update the invitee list and sending identity. Send meeting mail only when requested.
pub fn organize(cfg: &Config, paths: &Paths, args: &[String]) -> Result<()> {
    let opts = parse_args(args.get(1..).unwrap_or_default(), &["from", "to"], &["send"], 1)?;
    let title = opts.positional.first().ok_or_else(|| anyhow!("{}", crate::USAGE))?;
    let (o, calendar) = event(cfg, paths, title)?;
    let cal = &calendar;
    let uid = o.ical.children_named("VEVENT").next().map(|e| e.text("UID")).unwrap_or_default();
    let from_addr = opts.get("from").ok_or_else(|| anyhow!("--from ADDRESS (one of your identities)"))?;
    let acct = cfg.accounts.iter().find(|a| a.is_me(&from_addr)).ok_or_else(|| anyhow!("{from_addr} isn't one of your addresses"))?;
    let from = Addr { name: acct.identity(&from_addr).and_then(|i| i.name.clone()), email: from_addr.clone() };
    let to: Vec<Addr> = opts.get("to").map(|t| thurn_core::compose::parse_addrs(&t)).unwrap_or_default();
    let root = block_on(invite::organize(cfg, paths, cal, &o, &uid, &acct.name, &from, &to))?;
    println!("invited {} from {from_addr}", to.iter().map(|a| a.email.as_str()).collect::<Vec<_>>().join(", "));
    if opts.has("send") {
        println!("{}", block_on(invite::send_invitations(cfg, paths, cal, &o, &root, &uid, "REQUEST", &[]))?);
    }
    Ok(())
}

/// Notify invitees before deleting the event.
pub fn cancel(cfg: &Config, paths: &Paths, args: &[String]) -> Result<()> {
    let opts = parse_args(args.get(1..).unwrap_or_default(), &[], &[], 1)?;
    let title = opts.positional.first().ok_or_else(|| anyhow!("{}", crate::USAGE))?;
    let (o, calendar) = event(cfg, paths, title)?;
    let cal = &calendar;
    anyhow::ensure!(!cal.readonly, "{} is read only", cal.name);
    let acct = cfg.pim_account(&cal.account)?;
    let uid = o.ical.children_named("VEVENT").next().map(|e| e.text("UID")).unwrap_or_default();
    println!("{}", block_on(invite::send_invitations(cfg, paths, cal, &o, &o.ical, &uid, "CANCEL", &[]))?);
    block_on(calendar::delete(&acct, paths, cal, &o))?;
    println!("deleted {title}");
    Ok(())
}

/// Reply from the identity that originally received the invitation.
pub fn answer(cfg: &Config, paths: &Paths, args: &[String]) -> Result<()> {
    let opts = parse_args(args.get(1..).unwrap_or_default(), &["comment", "on"], &["no-response"], 2)?;
    let (Some(title), Some(verb)) = (opts.positional.first(), opts.positional.get(1)) else { bail!("{}", crate::USAGE) };
    let ps = match verb.as_str() {
        "accept" => "ACCEPTED",
        "maybe" => "TENTATIVE",
        "decline" => "DECLINED",
        v => bail!("{v}: accept, maybe or decline"),
    };
    let (o, calendar) = event(cfg, paths, title)?;
    let cal = &calendar;
    let notify = !opts.switches.iter().any(|s| s == "no-response");
    anyhow::ensure!(notify || opts.get("comment").is_none(), "A comment requires sending a response email");
    let response = notify.then(|| opts.get("comment").unwrap_or_default());
    if let Some(day) = opts.get("on") {
        // Scope the response to the selected occurrence.
        let d = Date::strptime("%Y-%m-%d", &day).map_err(|_| anyhow!("--on 2026-12-14"))?;
        let (start, end) = calendar::day_bounds(calendar::Tz::LOCAL, d)?;
        let occ = calendar::occurrences(std::slice::from_ref(&o), start, end)
            .into_iter()
            .find(|x| x.recurring)
            .ok_or_else(|| anyhow!("{title:?} doesn't repeat on {day}"))?;
        let k = occ.instance.ok_or_else(|| anyhow!("not part of a series"))?;
        println!("{}", block_on(invite::respond_one(cfg, paths, &o, cal, &occ.uid, k, occ.end - occ.start, ps, response.as_deref()))?);
        return Ok(());
    }
    println!("{}", block_on(invite::respond(cfg, paths, &o, cal, ps, response.as_deref()))?);
    Ok(())
}
