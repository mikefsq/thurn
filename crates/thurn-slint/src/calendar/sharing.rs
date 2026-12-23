//! Finding calendars of an account, and who may use a calendar.
use super::{dialogs::{on, parent}, jobs, management, sidebar, tasks, ui, views, window};
use crate::Gui;
use slint::{ModelRc, VecModel};
use std::rc::Rc;
use thurn_app::{config::Account, jobs::work, runtime};
use thurn_mail::send::block_on;
use thurn_pim::{calendar::{self as cal, Access, Calendar, Share, Sharing}, graph_calendar};
use thurn_store::store::Store;

crate::screen!(crate::ui::calendar => SharingWindow, BrowseWindow);

/// Account state: its section of the side bar is closed.
const COLLAPSED: &str = "calendar.sidebar.collapsed";

fn interrupted<T>(result: Result<anyhow::Result<T>, String>) -> Result<T, String> {
    result.map_err(|_| "The calendar request was interrupted.".to_owned())?.map_err(|e| format!("{e:#}"))
}

/// Text and address of the provider's own page. No address means advice only.
fn provider(account: &Account) -> (&'static str, &'static str) {
    if account.fastmail_server() { ("Add people or recover shares in Fastmail", "https://app.fastmail.com/settings/calendar?sessionpicker=1") }
    else if account.icloud_server() { ("Manage invitations in iCloud Calendar", "https://www.icloud.com/calendar/") }
    else if graph_calendar::uses_graph(account) { ("Accept or add shared calendars in Outlook", "https://outlook.office.com/calendar/") }
    else if cal::google_dav(account) { ("Choose calendars for Google sync", "https://calendar.google.com/calendar/syncselect") }
    else { ("Missing a shared calendar? Accept the invitation with your provider, then refresh.", "") }
}

pub fn browse(g: &Gui, account: &str) { browse_shared(g, account, None); }

/// `email` lists what this person shares.
fn browse_shared(g: &Gui, key: &str, email: Option<String>) {
    let Ok(account) = g.cfg().pim_account(key) else { return };
    let Ok(d) = ui::BrowseWindow::new() else { return };
    let google = cal::google_dav(&account);
    d.set_heading(format!("Browse Calendars and Lists — {}", g.account_label(key)).into());
    let (text, link) = provider(&account);
    d.set_provider(text.into());
    d.set_provider_link(link.into());
    d.on_open_provider(move || crate::system::open_uri(link));
    if email.is_none() && (account.jmap_calendars() || google) {
        d.set_find_hint(if google { "Shared Google calendar ID" } else { "Owner’s email address" }.into());
        d.set_find_label(if google { "Subscribe" } else { "Find Shared Calendars" }.into());
    }
    d.set_empty(if email.is_some() { "No additional calendars found. Check the provider’s sharing settings." } else { "This account has no available calendars or task lists." }.into());
    let frame = g.open_modal(&d, parent(g).as_ref());
    let me = account.clone();
    d.on_find(on(g, &d, &frame, move |g, d, frame| {
        let text = d.get_find_text().trim().to_owned();
        if text.is_empty() { return; }
        frame.close();
        if !google { return browse_shared(g, &me.name, Some(text)); }
        let (a, paths) = (me.clone(), g.paths.clone());
        jobs::run(g, "Adding Google calendar", move || block_on(cal::google_membership(&a, &paths, &text, true))
            .map(|_| "Added Google calendar".to_owned()).map_err(|e| format!("{e:#}")));
    }));
    let (g, paths, d, frame) = (g.weak(), g.paths.clone(), slint::ComponentHandle::as_weak(&d), Rc::downgrade(&frame));
    runtime::spawn(async move {
        let a = account.clone();
        let found = work("calendars", move || match email {
            Some(email) => block_on(cal::find_shared(&a, &paths, &email)),
            None => block_on(cal::browse(&a, &paths)),
        }).await;
        let (Some(g), Some(d), Some(frame)) = (g.upgrade(), d.upgrade(), frame.upgrade()) else { return };
        let found = match interrupted(found) {
            Ok(found) => Rc::new(found),
            Err(e) => return d.set_message(e.into()),
        };
        let cached = cal::calendars(&g.store).unwrap_or_default();
        d.set_found(ModelRc::new(VecModel::from_iter(found.iter().map(|c| {
            let saved = saved(&g, &account.name, &c.url);
            let paused = cached.iter().any(|s| s.account == account.name && s.url == c.url && !s.sync_enabled);
            let visible = saved.as_ref().is_some_and(|s| (!s.has_events() || !g.calendar.hidden.borrow().contains(&s.id))
                && (!s.has_tasks() || s.tasks_visible(&g.store).unwrap_or(false)));
            let title = if c.details.service == cal::Service::Jmap { "Account" } else { "Owner" };
            let owner = if c.owner.is_empty() { "Unknown" } else { &c.owner };
            ui::FoundCalendar {
                name: (&c.name).into(),
                note: format!("{} · {title} · {owner} · {}", c.contents(), c.details.access_label()).into(),
                action: if !c.subscribed { "Subscribe" } else if paused { "Sync paused" } else if saved.is_none() { "Sync" } else if !visible { "Show" } else { "Added" }.into(),
                enabled: (!paused && !visible) || !c.subscribed,
                can_leave: cal::google_subscription(c, &account).is_some(),
            }
        }))));
        d.set_message("".into());
        let row = |run: fn(&Rc<Gui>, &Account, &cal::AvailableCalendar)| {
            let (g, frame, found, account) = (g.weak(), Rc::downgrade(&frame), found.clone(), account.clone());
            move |i: i32| if let (Some(g), Some(frame), Some(c)) = (g.upgrade(), frame.upgrade(), found.get(i as usize)) {
                frame.close();
                run(&g, &account, c);
            }
        };
        d.on_leave(row(leave));
        d.on_act(row(add));
    });
}

fn saved(g: &Gui, account: &str, url: &str) -> Option<Calendar> {
    g.calendar.cals.borrow().iter().find(|s| s.account == account && s.url == url).cloned()
}

fn leave(g: &Rc<Gui>, account: &Account, c: &cal::AvailableCalendar) {
    let Some(key) = cal::google_subscription(c, account) else { return };
    let (a, paths) = (account.clone(), g.paths.clone());
    management::confirm_membership(g, format!("{} ({})", c.name, account.label()), false, move || block_on(cal::google_membership(&a, &paths, &key, false)));
}

/// Show a stored calendar, or subscribe and sync.
fn add(g: &Rc<Gui>, account: &Account, c: &cal::AvailableCalendar) {
    let _ = g.store.set_state(&account.name, COLLAPSED, None);
    if let Some(s) = saved(g, &account.name, &c.url).filter(|_| c.subscribed) {
        if s.has_events() { window::show_calendar(g, s.id, true); }
        if s.has_tasks() {
            if let Err(e) = s.show_tasks(&g.store, true) { return window::status(g, &e.to_string()); }
            crate::system::agenda_changed(g);
            tasks::fill(g);
        }
        sidebar::fill(g);
        return views::redraw(g);
    }
    let (a, paths, c) = (account.clone(), g.paths.clone(), c.clone());
    jobs::run(g, "Adding calendar", move || block_on(async {
        if !c.subscribed {
            cal::membership(&a, &paths, &c, true).await?;
            return Ok(format!("Subscribed to {}", c.name));
        }
        let outcome = cal::sync(&a, &paths).await?;
        anyhow::ensure!(Store::open(&paths)?.calendars()?.iter().any(|r| r.account == a.name && r.url == c.url),
            if cal::google_dav(&a) { "Enable this calendar in Google’s calendar sync settings, then refresh." }
            else { "The server did not return this calendar during sync." });
        anyhow::Ok(format!("Added {} ({outcome})", c.name))
    }).map_err(|e| format!("{e:#}")));
}

pub fn sharing(g: &Gui, c: &Calendar) {
    let Ok(account) = g.cfg().pim_account(&c.account) else { return };
    let Ok(d) = ui::SharingWindow::new() else { return };
    d.set_heading(format!("Sharing — {}", c.name).into());
    d.set_name((&c.name).into());
    d.set_both_kinds(c.has_tasks() && c.has_events());
    let (text, link) = provider(&account);
    d.set_provider(text.into());
    d.set_provider_link(link.into());
    d.on_open_provider(move || crate::system::open_uri(link));
    let frame = g.open_modal(&d, parent(g).as_ref());
    let (g, paths, c, d, frame) = (g.weak(), g.paths.clone(), c.clone(), slint::ComponentHandle::as_weak(&d), Rc::downgrade(&frame));
    runtime::spawn(async move {
        let source = c.clone();
        let list = work("sharing", move || block_on(cal::sharing(&account, &paths, &source))).await;
        let (Some(g), Some(d), Some(frame)) = (g.upgrade(), d.upgrade(), frame.upgrade()) else { return };
        let list = match interrupted(list) {
            Ok(list) => Rc::new(list),
            Err(e) => return d.set_message(e.into()),
        };
        let access = cal::Details { rights: list.rights.clone(), ..Default::default() }.access_label();
        d.set_note(format!("Account · {}\nYour access · {access}", list.owner).into());
        d.set_listed(list.listed);
        d.set_may_share(list.may_share);
        d.set_has_directory(list.has_directory);
        d.set_people(people(&list));
        d.set_message("".into());
        let (l, cal2) = (list.clone(), c.clone());
        d.on_add(on(&g, &d, &frame, move |g, d, frame| {
            let access = if d.get_role() == 0 { Access::View } else { Access::Edit };
            confirm(g, frame, &cal2, &l, None, d.get_email().trim().into(), Some(access));
        }));
        let (g, frame) = (g.weak(), Rc::downgrade(&frame));
        d.on_change(move |i, access| if let (Some(g), Some(frame), Some(person)) = (g.upgrade(), frame.upgrade(), list.people.get(i as usize)) {
            let access = [Some(Access::View), Some(Access::Edit), None][access as usize];
            confirm(&g, &frame, &c, &list, Some(person.clone()), String::new(), access);
        });
    });
}

fn people(list: &Sharing) -> ModelRc<ui::Person> {
    ModelRc::new(VecModel::from_iter(list.people.iter().map(|p| {
        let mut note = p.access.label().to_string();
        if p.can_reshare { note.push_str(" · Can share"); }
        if p.can_delete { note.push_str(" · Can delete calendar"); }
        if !p.email.is_empty() { note.push_str(&format!("\n{}", p.email)); }
        let may = list.may_share && p.identified;
        ui::Person {
            name: (&p.name).into(),
            note: note.into(),
            can_change: may && p.editable,
            can_remove: may && p.removable,
            access: if p.access == Access::View { 0 } else if p.access == Access::Edit { 1 } else { 2 },
        }
    })))
}

fn confirm(g: &Rc<Gui>, frame: &Rc<crate::windows::Frame>, c: &Calendar, list: &Rc<Sharing>, person: Option<Share>, email: String, access: Option<Access>) {
    let Ok(account) = g.cfg().pim_account(&c.account) else { return };
    let name = person.as_ref().map_or(&email, |p| if p.email.is_empty() { &p.name } else { &p.email });
    let question = match access {
        Some(a) => format!("Give {name} {} access to {}?", a.label(), c.name),
        None => format!("Remove {name} from {}?", c.name),
    };
    let detail = format!("Owner · {}\nYour access · {}\n{}", list.owner, list.access.label(),
        if c.has_events() && c.has_tasks() { "This changes access to events and tasks for this person." }
        else { "This changes access on the server. Your provider may notify this person." });
    let (weak, panel, paths, c, list) = (g.weak(), Rc::downgrade(frame), g.paths.clone(), c.clone(), (**list).clone());
    g.confirm_in(Some(frame), &question, &detail, if access.is_none() { "Remove" } else { "Share" }, move || {
        let (Some(g), Some(panel)) = (weak.upgrade(), panel.upgrade()) else { return };
        panel.close();
        jobs::run_then(&g, "Updating calendar sharing", move |g| sharing(g, &c), move || {
            block_on(cal::change_share(&account, &paths, &list, person.as_ref(), &email, access))
                .map(|_| "Calendar sharing updated".into()).map_err(|e| format!("{e:#}"))
        });
    });
}
