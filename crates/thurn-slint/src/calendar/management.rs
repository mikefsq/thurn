//! Manage Calendars and Lists, and changes to one calendar.
use super::{dialogs::{self, on, parent}, editor::{fields, hex, leave}, feed, jobs, sharing, ui, window};
use crate::{Gui, addresses::strings, windows::Frame};
use slint::{ModelRc, VecModel};
use std::rc::Rc;
use thurn_app::{accounts, runtime};
use thurn_mail::send::block_on;
use thurn_pim::calendar::{self as cal, Calendar, CollectionKind::{self, Events, Tasks}, Service};
use thurn_store::store::Store;

crate::screen!(crate::ui::calendar => ManageWindow, CalendarInfo);

const INFO: &str = "Info…";
const SHARING: &str = "Sharing…";
const PAUSE: &str = "Pause Sync…";
const RESUME: &str = "Resume Sync";
const JOIN: &str = "Subscribe…";
const LEAVE: &str = "Unsubscribe…";
const LEAVE_GOOGLE: &str = "Remove from Google Calendar…";
const DEFAULT: &str = "Set Provider Default…";

pub fn manage(g: &Gui) {
    let Ok(d) = ui::ManageWindow::new() else { return };
    let cfg = g.cfg();
    let mut notes = vec![];
    let work = g.store.task_operations(None).unwrap_or_else(|e| { notes.push(e.to_string()); vec![] });
    d.set_pending(ModelRc::new(VecModel::from_iter(work.iter().map(|op| {
        let summary = op.draft.as_ref().or(op.original.as_ref()).and_then(|s| cal::parse_ical(s))
            .and_then(|r| r.children_named("VTODO").find(|t| t.text("UID") == op.uid).map(|t| t.text("SUMMARY"))).unwrap_or_default();
        ui::PendingChange {
            title: format!("{summary} · {} · {} · {}", cfg.account_label(&op.account), op.action(), op.state).into(),
            detail: format!("Original\n{}\n\nLocal change\n{}", op.original.as_deref().unwrap_or("New task"), op.draft.as_deref().unwrap_or("Delete task")).into(),
            button: match op.state.as_str() { "sending" => "", "pending" => "Undo", _ => "Discard…" }.into(),
        }
    }))));
    let history = g.store.task_history().unwrap_or_default();
    d.set_history(strings(history.iter().map(|h| format!("{} · {} · {}", h.summary(), cfg.account_label(&h.account), h.action()))));
    let accounts = cal::accounts(&cfg);
    let browse: Vec<_> = accounts.iter().filter(|a| a.calendars_enabled()).map(|a| (a.name.clone(), format!("Browse {}…", a.label()))).collect();
    d.set_browse(strings(browse.iter().map(|(_, text)| text.clone())));
    let mut shown = vec![];
    match cal::configured_calendars(&g.store, &cfg) {
        Err(e) => notes.push(e.to_string()),
        Ok(cals) => {
            for (kind, key, text) in [(Events, &cfg.calendar.default_calendar, "event calendar"), (Tasks, &cfg.calendar.default_task_list, "task list")] {
                if key.is_some() && kind.destination(&cfg, &g.calendar.cals.borrow()).is_err() {
                    notes.push(format!("Default {text} unavailable. Choose a new default below."));
                }
            }
            let group = |c: &Calendar| {
                if c.is_subscription() { cal::subscription(&cfg, c).map(|_| "Subscriptions") }
                else if !c.is_local() && !accounts.iter().any(|a| a.name == c.account) { None }
                else if c.delegated || c.details.owned == Some(false) { Some("Shared") }
                else if c.has_tasks() && !c.has_events() { Some("Task Lists") }
                else { Some("Calendars") }
            };
            for heading in ["Calendars", "Task Lists", "Shared", "Subscriptions"] {
                shown.extend(cals.iter().filter(|c| group(c) == Some(heading)).enumerate().map(|(i, c)| (if i == 0 { heading } else { "" }, c.clone())));
            }
        }
    }
    d.set_notes(strings(notes));
    d.set_collections(ModelRc::new(VecModel::from_iter(shown.iter().map(|(heading, c)| row(g, heading, c)))));
    let frame = g.open_modal(&d, parent(g).as_ref());

    d.on_new_calendar(on(g, &d, &frame, |g, _, frame| { frame.close(); dialogs::new_collection(g, false, Events); }));
    d.on_new_list(on(g, &d, &frame, |g, _, frame| { frame.close(); dialogs::new_collection(g, false, Tasks); }));
    d.on_browse_account(at(g, &frame, move |g, frame, i| if let Some((key, _)) = browse.get(i) { frame.close(); sharing::browse(g, key); }));
    d.on_discard(at(g, &frame, move |g, frame, i| if let Some(op) = work.get(i) {
        let (id, weak, panel) = (op.id.clone(), g.weak(), Rc::downgrade(frame));
        g.confirm_in(Some(frame), "Discard the saved task change?", "This removes the local change. Any change already accepted by the server will remain.", "Discard", move || {
            let Some(g) = weak.upgrade() else { return };
            if let Err(e) = g.store.discard_task_operation(&id) { return g.alert_in(panel.upgrade().as_ref(), &e.to_string(), ""); }
            if let Some(panel) = panel.upgrade() { panel.close(); }
            window::reload(&g);
        });
    }));
    d.on_undo(at(g, &frame, move |g, frame, i| if let Some(h) = history.get(i) {
        let (id, account, weak, panel) = (h.id.clone(), h.account.clone(), g.weak(), Rc::downgrade(frame));
        g.confirm_in(Some(frame), "Undo synced task change?", "This sends a new change to the provider. If the task has changed, undo will stop.", "Undo", move || {
            let Some(g) = weak.upgrade() else { return };
            let Ok(a) = g.cfg().pim_account(&account) else { return };
            if let Some(panel) = panel.upgrade() { panel.close(); }
            let paths = g.paths.clone();
            jobs::run(&g, "Undoing task change", move || block_on(cal::undo_task_change(&a, &paths, &id)).map(|_| "Task change undone".to_owned()).map_err(|e| format!("{e:#}")));
        });
    }));
    let cals: Rc<Vec<_>> = Rc::new(shown.into_iter().map(|(_, c)| c).collect());
    let toggle = |kind: CollectionKind| {
        let (g, cals) = (g.weak(), cals.clone());
        move |i: i32, on: bool| if let (Some(g), Some(c)) = (g.upgrade(), cals.get(i as usize)) {
            if kind == Events { window::show_calendar(&g, c.id, on); }
            else if let Err(e) = c.show_tasks(&g.store, on) { return window::status(&g, &e.to_string()); }
            crate::system::agenda_changed(&g);
            window::reload(&g);
        }
    };
    d.on_show_events(toggle(Events));
    d.on_show_tasks(toggle(Tasks));
    let default = |kind: CollectionKind| {
        let cals = cals.clone();
        at(g, &frame, move |g, frame, i| if let Some(c) = cals.get(i).cloned() {
            frame.close();
            let paths = g.paths.clone();
            jobs::run_config(g, "Saving default", move || kind.set_default(&paths, &c).map(|_| format!("Saved default · {}", c.name)).map_err(|e| format!("{e:#}")));
        })
    };
    d.on_default_events(default(Events));
    d.on_default_tasks(default(Tasks));
    let (weak, panel) = (g.weak(), Rc::downgrade(&frame));
    d.on_act(move |i, action| if let (Some(g), Some(panel), Some(c)) = (weak.upgrade(), panel.upgrade(), cals.get(i as usize)) {
        panel.close();
        match action.as_str() {
            INFO => info(&g, c),
            SHARING => sharing::sharing(&g, c),
            PAUSE | RESUME => toggle_sync(&g, c),
            // A subscription by address has its own Unsubscribe.
            LEAVE if c.is_subscription() => delete(&g, c),
            JOIN | LEAVE | LEAVE_GOOGLE => toggle_membership(&g, c),
            DEFAULT => provider_default(&g, c),
            _ => delete(&g, c),
        }
    });
}

/// A row action with the live Gui and window.
fn at(g: &Gui, frame: &Rc<Frame>, run: impl Fn(&Rc<Gui>, &Rc<Frame>, usize) + 'static) -> impl Fn(i32) + 'static {
    let (g, frame) = (g.weak(), Rc::downgrade(frame));
    move |i| if let (Some(g), Some(frame)) = (g.upgrade(), frame.upgrade()) { run(&g, &frame, i as usize); }
}

fn row(g: &Gui, heading: &str, c: &Calendar) -> ui::CollectionRow {
    let cfg = g.cfg();
    let sync = if c.is_local() { "Local" } else if !c.sync_enabled { "Paused" }
        else if c.details.subscribed == Some(false) { "Not subscribed" }
        else if c.details.rights.read == Some(false) { "No access" } else { "Sync enabled" };
    let owner = if c.details.owned == Some(true) { "You" } else { c.details.owner.as_deref().or(c.remote_label()).unwrap_or("Unknown") };
    let remote = !c.is_local() && !c.is_subscription();
    let mut actions = vec![INFO];
    if remote && !c.details.service.native_tasks() { actions.push(SHARING); }
    if c.is_subscription() { actions.push(LEAVE); }
    else if c.can_delete() { actions.push(if c.has_tasks() && !c.has_events() { "Delete List…" } else { "Delete Calendar…" }); }
    let mut more = vec![];
    if remote {
        more.push(if c.sync_enabled { PAUSE } else { RESUME });
        if c.details.service == Service::Jmap && c.details.subscribed.is_some() { more.push(if c.details.subscribed == Some(true) { LEAVE } else { JOIN }); }
        else if (c.delegated || c.details.owned == Some(false)) && cfg.pim_account(&c.account).is_ok_and(|a| cal::google_dav(&a)) { more.push(LEAVE_GOOGLE); }
    }
    if c.details.service == Service::Jmap && c.can_add() && c.details.default_calendar != Some(true) { more.push(DEFAULT); }
    let kind = |kind: CollectionKind, used: bool, shown: bool, saved: &Option<String>, title: &str| {
        let active = saved.as_deref() == Some(&c.preference_key());
        ui::ShowRow {
            used, shown,
            default_text: if !kind.writable(c) { String::new() } else if active { format!("✓ {title}") } else { title.to_owned() }.into(),
            can_default: !active,
        }
    };
    let texts = |list: Vec<&str>| strings(list.into_iter().map(str::to_owned));
    ui::CollectionRow {
        heading: heading.into(),
        name: feed::calendar_label(g, c).into(),
        note: if remote { format!("{} · {sync} · Owner {owner}\n{}", c.contents(), c.details.access_label()) } else { format!("{} · {sync}", c.contents()) }.into(),
        both: c.has_events() && c.has_tasks(),
        actions: texts(actions),
        events: kind(Events, c.has_events(), c.visible, &cfg.calendar.default_calendar, "Default calendar"),
        tasks: kind(Tasks, c.has_tasks(), c.tasks_visible(&g.store).unwrap_or(false), &cfg.calendar.default_task_list, "Default task list"),
        more: texts(more),
    }
}

/// Name, colour and facts of a calendar.
pub fn info(g: &Gui, c: &Calendar) {
    let Ok(d) = ui::CalendarInfo::new() else { return };
    fields(&d);
    d.set_heading(format!("{} — Info", c.name).into());
    d.set_name((&c.name).into());
    d.set_tint(feed::colour(g, c.id));
    d.set_editable(c.can_rename());
    let mut facts: Vec<(&str, String)> = vec![(if c.is_subscription() { "Subscribed to" } else { "Location" }, if c.is_local() { "On this computer".into() } else { c.url.clone() })];
    if c.is_subscription() {
        let refresh = cal::subscription(&g.cfg(), c).and_then(|s| s.refresh.clone()).unwrap_or_else(|| "1h".into());
        facts.push(("Refresh", format!("Every {refresh} · Read only\nUnsubscribe to stop updates.")));
    } else if !c.is_local() {
        let i = &c.details;
        let account = g.account_label(&c.account);
        facts.push(("Account", match i.account_label.as_deref().filter(|r| *r != account) { Some(r) => format!("{account} · {r}"), None => account }));
        facts.push(("Service", match i.service {
            Service::Jmap => "JMAP",
            Service::Graph => "Microsoft 365",
            Service::GoogleTasks => "Google Tasks",
            Service::GraphTasks => "Microsoft To Do",
            Service::JmapTasks => "JMAP Tasks",
            Service::CalDav => "CalDAV",
            _ => "Sync to refresh",
        }.into()));
        if let Some(home) = &i.home { facts.push(("Home", home.clone())); }
        facts.push(("Owner", if i.owned == Some(true) { "You" } else { i.owner.as_deref().unwrap_or("Unknown") }.into()));
        facts.push(("Contents", c.contents().to_string()));
        facts.push(("Your access", i.access_label()));
        if let Some(on) = i.subscribed { facts.push(("Subscription", if on { "Subscribed" } else { "Not subscribed" }.into())); }
        facts.push(("Sync", if c.sync_enabled { "Enabled on this device" } else { "Paused on this device" }.into()));
    }
    d.set_facts(ModelRc::new(VecModel::from_iter(facts.into_iter().map(|(caption, text)| ui::Fact { caption: caption.into(), text: text.into() }))));
    let frame = g.open_modal(&d, parent(g).as_ref());
    let c = c.clone();
    d.on_accepted(on(g, &d, &frame, move |g, d, frame| {
        frame.close();
        let (mut name, mut colour) = (d.get_name().trim().to_owned(), hex(d.get_tint()));
        if name == c.name { name.clear(); }
        if c.color.eq_ignore_ascii_case(&colour) { colour.clear(); }
        if name.is_empty() && colour.is_empty() { return; }
        let (cfg, paths, c) = (g.cfg(), g.paths.clone(), c.clone());
        if c.is_subscription() {
            let Some(s) = cal::subscription(&cfg, &c).cloned() else { return };
            return jobs::run_config(g, "Saving", move || (|| {
                let cfg = accounts::set_subscription(&paths.config_file, &s.name, &name, &colour)?;
                // The cache follows at once, without a new download.
                if let Some(s) = cfg.subscriptions.iter().find(|x| x.url == s.url) {
                    Store::open(&paths)?.upsert_calendar(cal::SUBSCRIPTIONS, &c.url, &s.name, s.color.as_deref().unwrap_or(""), true, false)?;
                }
                anyhow::Ok("Saved".to_owned())
            })().map_err(|e| format!("{e:#}")));
        }
        let Ok(account) = cfg.pim_account(&c.account) else { return };
        jobs::run(g, "Saving", move || block_on(cal::set_calendar(&account, &paths, &c, &name, &colour)).map(|_| "Saved".into()).map_err(|e| format!("{e:#}")));
    }));
}

/// Delete a calendar, or unsubscribe from a feed.
pub fn delete(g: &Gui, c: &Calendar) {
    let (title, detail, button) = if c.is_subscription() {
        (format!("Unsubscribe from {}?", c.name), "Stop refreshing this read-only feed and remove its events from Thurn. The publisher’s calendar stays unchanged.".to_owned(), "Unsubscribe")
    } else {
        let kind = if c.has_tasks() && !c.has_events() { "task list" } else { "calendar" };
        let place = if c.is_local() { "on this computer" } else { "on the server for everyone using it on every device" };
        (format!("Delete the {kind} {}?", feed::calendar_label(g, c)),
            format!("This permanently deletes its {} {place}. Export first to keep a copy.", c.contents().to_lowercase()), "Delete with Contents")
    };
    let (weak, c) = (g.weak(), c.clone());
    g.confirm_in(parent(g).as_ref(), &title, &detail, button, move || {
        let Some(g) = weak.upgrade() else { return };
        let (cfg, paths) = (g.cfg(), g.paths.clone());
        if c.is_subscription() {
            let Some(s) = cal::subscription(&cfg, &c).cloned() else { return };
            return jobs::run_config(&g, "Unsubscribing", move || {
                let cfg = accounts::remove_subscription(&paths.config_file, &s.name).map_err(|e| format!("{e:#}"))?;
                let _ = block_on(cal::sync_subscriptions(&cfg, &paths, false));
                Ok(format!("Unsubscribed from {}", s.name))
            });
        }
        let Ok(account) = cfg.pim_account(&c.account) else { return };
        jobs::run(&g, "Deleting", move || block_on(cal::delete_calendar(&account, &paths, &c, true)).map(|_| format!("Deleted {}", c.name)).map_err(|e| format!("{e:#}")));
    });
}

fn provider_default(g: &Gui, c: &Calendar) {
    let (weak, c) = (g.weak(), c.clone());
    g.confirm_in(parent(g).as_ref(), &format!("Make {} the provider default?", feed::calendar_label(g, &c)),
        "This changes the default on the server for other clients too. Thurn’s own selection is separate.", "Set Default", move || {
            let Some(g) = weak.upgrade() else { return };
            let Ok(a) = g.cfg().pim_account(&c.account) else { return };
            let paths = g.paths.clone();
            jobs::run(&g, "Changing provider default", move || block_on(cal::set_provider_default(&a, &paths, &c)).map(|_| format!("Provider default · {}", c.name)).map_err(|e| format!("{e:#}")));
        });
}

fn toggle_sync(g: &Gui, c: &Calendar) {
    let c = c.clone();
    leave(g, move |g| {
        let Ok(a) = g.cfg().pim_account(&c.account) else { return };
        let (g, pause) = (g.clone(), c.sync_enabled);
        runtime::spawn(async move {
            if pause && g.choose(parent(&g).as_ref(), "Pause sync on this device?",
                "Hide this collection and stop reminders here. Your subscription, shared access and other devices stay unchanged.", &["Cancel", "Pause Sync"], None).await != 1 { return; }
            let paths = g.paths.clone();
            jobs::run(&g, "Updating sync", move || {
                Store::open(&paths).and_then(|s| s.set_calendar_sync(&c, !pause)).map_err(|e| e.to_string())?;
                if pause { return Ok(format!("Sync paused · {}", c.name)); }
                block_on(cal::sync(&a, &paths)).map_err(|e| format!("Sync enabled. Refresh failed. {e:#}"))?;
                Ok(format!("Sync resumed · {}", c.name))
            });
        });
    });
}

fn toggle_membership(g: &Gui, c: &Calendar) {
    let Ok(a) = g.cfg().pim_account(&c.account) else { return };
    let (paths, name, c) = (g.paths.clone(), feed::calendar_label(g, c), c.clone());
    let join = c.details.subscribed == Some(false);
    confirm_membership(g, name, join, move || block_on(cal::change_membership(&a, &paths, &c, join)));
}

pub fn confirm_membership(g: &Gui, name: String, join: bool, change: impl FnOnce() -> anyhow::Result<()> + Send + 'static) {
    leave(g, move |g| {
        let action = if join { "Subscribe" } else { "Unsubscribe" };
        let detail = if join { "Add this calendar to your provider account. Local sync preferences are preserved." }
            else { "Remove this calendar from your subscriptions on all devices. Its contents and access grants remain. Leaving the last calendar can hide a shared account. Use Browse or your provider’s calendar settings to add it again." };
        let weak = g.weak();
        g.confirm_in(parent(g).as_ref(), &format!("{action} · {name}?"), detail, action, move || if let Some(g) = weak.upgrade() {
            jobs::run(&g, "Updating subscription", move || change().map(|_| format!("Subscription updated · {name}")).map_err(|e| format!("{e:#}")));
        });
    });
}
