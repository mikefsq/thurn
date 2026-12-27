//! Settings window: page list, unsaved edits, saving and live apply.
//! accounts.rs fills the pages of accounts, general.rs the General page.
use crate::{Gui, screen, ui::settings as area, windows::Frame};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::{cell::{Cell, RefCell}, rc::Rc, sync::Arc};
use thurn_app::{accounts::migrate_signatures, config::{Config, DavKind, Rule}, engine::mail_changed};
use thurn_store::store::Row;

pub mod accounts;
pub mod form;
mod general;
mod key_review;
mod rules;
mod signatures;

pub use accounts::{file_sharing, repair, setup};
pub use key_review::review_key;

screen!(crate::ui::settings => SettingsWindow);
crate::rich_host!(crate::ui::settings => SettingsWindow);

type Next = Box<dyn FnOnce(&Rc<Gui>)>;

#[derive(Default)]
pub struct State {
    frame: RefCell<Option<Rc<Frame>>>,
    window: RefCell<Option<area::SettingsWindow>>,
    pub form: Rc<RefCell<form::Form>>,
    /// Key of the shown page. "" is General.
    pub account: RefCell<Option<String>>,
    pub accounts: accounts::State,
    rules: rules::State,
    signatures: signatures::State,
    /// The unsaved question is open.
    asking: Cell<bool>,
    /// Runs once the save it waits for is applied.
    after: RefCell<Option<Next>>,
    saving_location: Cell<bool>,
}

pub fn install(gui: &Rc<Gui>) {
    gui.commands.add("settings", |g, _| show(g, ""));
    gui.commands.add("rules", |g, _| open_rules(g, None));
    accounts::install(gui);
}

/// Parent for dialogs. None while the window is closed.
pub fn frame(gui: &Gui) -> Option<Rc<Frame>> { gui.settings.frame.borrow().clone() }

pub fn window(gui: &Gui) -> Option<area::SettingsWindow> {
    gui.settings.window.borrow().as_ref().map(ComponentHandle::clone_strong)
}

fn page(gui: &Gui) -> Option<String> { gui.settings.account.borrow().clone() }

pub fn list<T: Clone + 'static>(items: impl IntoIterator<Item = T>) -> ModelRc<T> { ModelRc::new(VecModel::from_iter(items)) }

pub fn color(hex: &str) -> Option<slint::Color> {
    let n = u32::from_str_radix(hex.trim().strip_prefix('#').filter(|h| h.len() == 6)?, 16).ok()?;
    Some(slint::Color::from_rgb_u8((n >> 16) as u8, (n >> 8) as u8, n as u8))
}

/// "" opens the first account, or leaves an open window on its page.
pub fn show(gui: &Gui, account: &str) {
    if let Some(frame) = frame(gui) {
        frame.present();
        if !account.is_empty() && page(gui).as_deref() != Some(account) {
            let key = account.to_owned();
            leave(gui, move |g| fill_list(g, Some(&key)));
        }
        return;
    }
    match create(gui, Some(account).filter(|a| !a.is_empty())) {
        Ok(frame) => frame.present(),
        Err(e) => gui.status(&format!("Cannot open Settings: {e}"), true),
    }
}

fn create(gui: &Gui, account: Option<&str>) -> Result<Rc<Frame>, slint::PlatformError> {
    let window = area::SettingsWindow::new()?;
    let on = |f: fn(&Gui)| { let g = gui.weak(); move || if let Some(g) = g.upgrade() { f(&g); } };
    window.on_save(on(save));
    window.on_revert(on(|g| if let Some(key) = page(g) { show_account(g, &key); say(g, "reverted", false); }));
    window.on_test(on(accounts::test));
    window.on_retry(on(reconnect));
    window.on_add(on(|g| leave(g, |g| accounts::add(g))));
    window.on_remove(on(|g| leave(g, |g| accounts::remove(g))));
    let g = gui.weak();
    window.on_select(move |key| if let Some(g) = g.upgrade() { select(&g, &key); });
    let colors = window.global::<area::Colors>();
    colors.on_hex(|c| slint::format!("#{:02x}{:02x}{:02x}", c.red(), c.green(), c.blue()));
    colors.on_parse(|text, fallback| color(&text).unwrap_or(fallback));
    let g = gui.weak();
    form::wire(&window.global::<area::Form>(), &gui.settings.form, move |key| {
        let Some(g) = g.upgrade() else { return };
        if page(&g).as_deref() == Some("") { general::edited(&g, key); } else { accounts::edited(&g, key); }
        changed(&g);
    });
    general::connect(gui, &window);
    signatures::connect(gui, &window);
    rules::connect(gui, &window);
    accounts::connect(gui, &window);

    let frame = gui.adopt(&window, None, false);
    frame.keep_above_workspaces();
    let (g, f) = (gui.weak(), Rc::downgrade(&frame));
    frame.may_close.replace(Some(Rc::new(move || {
        let Some(g) = g.upgrade() else { return true };
        if busy(&g) || g.settings.asking.get() { return false; }
        if !dirty(&g) { return true; }
        let f = f.clone();
        g.settings.after.replace(Some(Box::new(move |_| if let Some(f) = f.upgrade() { f.close(); })));
        save(&g);
        // Validation failures keep the window open without a pending close.
        if !busy(&g) { g.settings.after.take(); }
        false
    })));
    let g = gui.weak();
    frame.on_closed(move || if let Some(g) = g.upgrade() {
        let s = &g.settings;
        s.frame.take();
        s.window.take();
        s.account.take();
        s.after.take();
        s.asking.set(false);
        s.form.replace(Default::default());
        rules::reset(&g);
        signatures::reset(&g);
    });
    gui.settings.window.replace(Some(window));
    gui.settings.frame.replace(Some(frame.clone()));
    let migrated = if gui.store.removal_pending().unwrap_or(true) { Ok(false) } else { migrate_signatures(&gui.paths.config_file) };
    fill_list(gui, account);
    match migrated {
        Ok(true) => say(gui, "Signatures are now in General → Signatures; each identity picks one.", false),
        Ok(false) => {}
        Err(e) => say(gui, &format!("{e:#}"), true),
    }
    if gui.engine.applying.get() { applying(gui); } else { retry_state(gui, !gui.engine.available()); }
    Ok(frame)
}

pub fn say(gui: &Gui, text: &str, error: bool) {
    if let Some(w) = window(gui) {
        w.set_status(text.into());
        w.set_status_error(error);
        crate::system::repaint(w.window());
    }
}

/// Settings on disk. The running ones can be older.
pub fn config(gui: &Gui) -> Option<Config> { Config::load_for_setup(&gui.paths.config_file).ok() }

fn busy(gui: &Gui) -> bool { window(gui).is_some_and(|w| w.get_busy()) }

/// Read the page list again and open `select`, or the first account.
pub fn fill_list(gui: &Gui, select: Option<&str>) {
    let (Some(w), Some(cfg)) = (window(gui), config(gui)) else { return };
    gui.settings.account.take();
    let mut rows = vec![area::AccountRow { title: "General".into(), detail: "All accounts".into(), ..Default::default() }];
    let mut last = "";
    let mut problem = None;
    let mut add = |group: &'static str, key: &str, title: &str, detail: &str, icon, color| {
        let head = if std::mem::replace(&mut last, group) == group { "" } else { group };
        rows.push(area::AccountRow { key: key.into(), title: title.into(), detail: detail.into(), group: head.into(), icon, color });
    };
    use area::RowIcon::{Calendar, Contacts, Dot, None as Plain};
    for a in cfg.accounts.iter().filter(|a| a.mail_enabled).chain(cfg.accounts.iter().filter(|a| !a.mail_enabled)) {
        let detail = if !a.enabled {
            a.provider_name().map_or_else(|| "Account disabled".into(), |p| format!("{p} · Disabled"))
        } else if a.mail_enabled {
            match a.provider_name() {
                Some(p) if !a.receives_graph() => format!("{p} · {}", a.mail_protocol()),
                _ => a.server(),
            }
        } else {
            let on = [(a.dav.as_ref().is_some_and(|d| d.enabled != Some(false)), "Contacts"),
                (a.calendars_enabled(), "Calendars"), (a.tasks_enabled(), "Tasks")];
            let services: Vec<_> = on.into_iter().filter_map(|(on, name)| on.then_some(name)).collect();
            if services.is_empty() { "Mail disabled".into() } else { services.join(" · ") }
        };
        let group = if a.mail_enabled { "Mail Accounts" } else { "Calendars & Contacts" };
        add(group, &a.name, cfg.account_label(&a.name), &detail, Dot, color(&cfg.account_color(&a.name)).unwrap_or_default());
    }
    for d in &cfg.dav {
        let icon = if d.kind == DavKind::Carddav { Contacts } else { Calendar };
        add("Calendars & Contacts", &d.name, cfg.account_label(&d.name), d.kind.label(), icon, Default::default());
    }
    match thurn_mail::sharing::Accounts::load(&gui.paths) {
        Ok(found) => for s in &found.storage {
            let detail = if s.read_only { format!("{} · read only", s.bucket) } else { s.bucket.clone() };
            add("File Storage", &format!("{}{}", accounts::STORAGE_PREFIX, s.id), &s.name, &detail, Plain, Default::default());
        },
        Err(e) => problem = Some(format!("Cannot read storage accounts: {e:#}")),
    }
    for l in &cfg.local {
        add("Local Archives", &l.name, cfg.account_label(&l.name), "Local Maildir", Plain, Default::default());
    }
    let at = match select {
        Some(key) => rows.iter().position(|r| r.key == key).unwrap_or(0),
        None => usize::from(rows.len() > 1),
    };
    let key = rows[at].key.clone();
    w.set_accounts(list(rows));
    show_account(gui, &key);
    if let Some(problem) = problem { say(gui, &problem, true); }
}

/// Show this page with the saved values.
pub fn show_account(gui: &Gui, key: &str) {
    let (Some(w), Some(cfg)) = (window(gui), config(gui)) else { return };
    use slint::Model;
    let Some((at, row)) = w.get_accounts().iter().enumerate().find(|(_, r)| r.key == key) else { return };
    let tab = w.global::<area::Form>().get_tab();
    gui.settings.account.replace(Some(key.into()));
    gui.settings.form.replace(Default::default());
    say(gui, "", false);
    if key.is_empty() { general::load(gui, &cfg); } else { accounts::load(gui, key); }
    form::refresh(&w.global::<area::Form>());
    set_tab(gui, &tab);
    w.set_at(at as i32);
    w.set_label(cfg.accounts.iter().find(|a| a.name == key).map_or(row.title, |_| cfg.account_label(key).into()));
    w.set_local(cfg.local.iter().any(|l| l.name == key));
    w.set_account(key.into());
    changed(gui);
}

/// First tab when the page has none of this name.
pub fn set_tab(gui: &Gui, title: &str) {
    use slint::Model;
    let Some(w) = window(gui) else { return };
    let form = w.global::<area::Form>();
    let tabs = form.get_tabs();
    form.set_tab(tabs.iter().find(|t| t == title).or_else(|| tabs.row_data(0)).unwrap_or_default());
}

fn select(gui: &Gui, key: &str) {
    if page(gui).as_deref() == Some(key) { return; }
    let key = key.to_owned();
    leave(gui, move |g| show_account(g, &key));
}

pub fn dirty(gui: &Gui) -> bool {
    match page(gui).as_deref() {
        Some("") => gui.settings.form.borrow().dirty() || signatures::changed(gui) || rules::dirty(gui),
        Some(_) => gui.settings.form.borrow().dirty(),
        None => false,
    }
}

/// Call after any edit.
pub fn changed(gui: &Gui) {
    if let Some(w) = window(gui) { w.set_dirty(dirty(gui)); }
}

/// Run `next` now, or after the user saved or discarded the edits of this page.
pub fn leave(gui: &Gui, next: impl FnOnce(&Rc<Gui>) + 'static) {
    let g = gui.rc();
    if gui.settings.asking.get() || busy(gui) { return; }
    let Some(frame) = frame(gui).filter(|_| dirty(gui)) else { return next(&g) };
    gui.settings.asking.set(true);
    let key = page(gui).unwrap_or_default();
    let label = window(gui).map(|w| w.get_label()).unwrap_or_default();
    thurn_app::runtime::spawn(async move {
        let choice = g.unsaved(&frame, &label).await;
        g.settings.asking.set(false);
        if !frame.is_open() || page(&g).as_deref() != Some(&key) { return; }
        match choice {
            Some(true) => {
                g.settings.after.replace(Some(Box::new(next)));
                save(&g);
                // A rejected value leaves the form as it is.
                if !busy(&g) { g.settings.after.take(); }
            }
            Some(false) => {
                show_account(&g, &key);
                next(&g);
            }
            None => {}
        }
    });
}

/// Go on with what waited for this save.
pub fn finish_save(gui: &Gui) {
    if busy(gui) { return; }
    let next = gui.settings.after.take();
    if let Some(next) = next { next(&gui.rc()); }
}

fn save(gui: &Gui) {
    match page(gui).as_deref() {
        Some("") => general::save(gui),
        Some(_) => accounts::save(gui),
        None => {}
    }
}

/// Use saved settings now. Restarts the mail worker only when it needs that.
pub fn apply(gui: &Gui, cfg: Config, reconnect: bool) {
    let old = gui.cfg();
    let workers = ((old.accounts != cfg.accounts || old.local != cfg.local) && mail_changed(&old, &cfg))
        || old.filters.scan_incoming() != cfg.filters.scan_incoming();
    crate::system::refresh_settings(gui, cfg, reconnect);
    if reconnect || workers || !gui.engine.available() { gui.reload_sync(None); }
}

/// Load the file again without restarting mail.
pub fn reload_config(gui: &Gui) {
    let g = gui.rc();
    thurn_app::runtime::spawn(async move {
        reload_with(&g, async || {
            let file = g.paths.config_file.clone();
            thurn_app::jobs::work("settings", move || Config::load_for_setup(&file)).await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Settings loader stopped.")))
        }).await;
    });
}

async fn reload_with(g: &Gui, mut load: impl AsyncFnMut() -> anyhow::Result<Config>) {
    loop {
        let before = g.cfg();
        let loaded = load().await;
        // Newer settings arrived while this read ran.
        if !Arc::ptr_eq(&before, &g.cfg()) { continue; }
        match loaded {
            Ok(cfg) => crate::system::refresh_settings(g, cfg, false),
            Err(e) => g.status(&format!("Cannot reload settings: {e:#}"), true),
        }
        break;
    }
}

/// Report a finished edit of config.toml and use it.
pub fn saved(gui: &Gui) {
    accounts::clear_checks(gui);
    say(gui, "Settings applied.", false);
    reload_config(gui);
}

pub fn say_applied(gui: &Gui) {
    say(gui, if accounts::needs_sign_in(gui) { "Settings applied. Sign in on the Account tab to finish." } else { "Settings applied." }, false);
}

pub fn reconnect(gui: &Gui) {
    if gui.store.removal_pending().unwrap_or(true) {
        gui.change_storage(|paths| {
            thurn_store::store::verify::recover(paths)?;
            Ok(None)
        });
    } else if let Some(cfg) = config(gui) {
        apply(gui, cfg, true);
    }
}

/// Call before a save that moves local mail, for the wait message.
pub fn moving_mail(gui: &Gui) { gui.settings.saving_location.set(true); }

fn retry_state(gui: &Gui, stopped: bool) -> bool {
    let pending = stopped && gui.store.removal_pending().unwrap_or(true);
    if let Some(w) = window(gui) {
        w.set_removal_pending(pending);
        w.set_retry_visible(stopped);
    }
    if pending { say(gui, "Account removal is unfinished. Sync is paused.", true); }
    pending
}

pub fn applying(gui: &Gui) {
    let Some(w) = window(gui) else { return };
    w.set_busy(true);
    w.set_retry_visible(false);
    say(gui, if gui.settings.saving_location.get() { "Moving local mail… Keep Thurn open until the move finishes." }
        else { "Applying mail settings…" }, false);
}

pub fn applied(gui: &Gui, result: anyhow::Result<()>, edit: anyhow::Result<Option<&'static str>>) {
    let location = gui.settings.saving_location.replace(false);
    let Some(w) = window(gui) else { return };
    w.set_busy(false);
    let next = accounts::take_sign_in(gui);
    let saved = edit.is_ok() && result.is_ok();
    if !saved { gui.settings.after.take(); }
    // Sync can restart for another reason while the user edits.
    if edit.is_ok() && (location || !dirty(gui)) { fill_list(gui, Some(&page(gui).unwrap_or_default())); }
    if retry_state(gui, result.is_err()) {
        if let Err(e) = result { say(gui, &format!("Sync paused. {e:#}"), true); }
        return;
    }
    match (result, edit) {
        (Err(e), _) => say(gui, &format!("Mail sync stopped. Check the settings and retry. {e:#}"), true),
        (_, Err(e)) => say(gui, &format!("Could not change storage: {e:#}"), true),
        (_, Ok(Some(warning))) => say(gui, warning, true),
        (_, Ok(None)) => match next {
            Some(account) => accounts::sign_in(gui, account),
            None => say_applied(gui),
        },
    }
    if saved { finish_save(gui); }
}

/// Open the rule editor. A given rule starts as a disabled draft.
fn open_rules(gui: &Gui, new: Option<Rule>) {
    if frame(gui).is_none() { show(gui, ""); }
    let Some(frame) = frame(gui) else { return };
    frame.present();
    leave(gui, move |g| {
        g.settings.rules.draft.replace(new);
        fill_list(g, Some(""));
        set_tab(g, "Rules");
    });
}

pub fn rule_from_message(gui: &Gui, row: &Row) {
    // The indexed address is there before the body is downloaded.
    let from = if row.id < 0 {
        gui.files.borrow().get(&row.id)
            .and_then(|raw| mail_parser::MessageParser::default().parse_headers(raw.as_slice()))
            .and_then(|m| m.from()?.first()?.address().map(str::to_owned))
    } else {
        gui.store.sender_addr(row.id).ok().flatten()
    };
    let mut rule = Rule {
        account: gui.account_of(row.folder_id).filter(|a| gui.cfg().accounts.iter().any(|x| x.name == *a)),
        ..Default::default()
    };
    if let Some(addr) = from.filter(|a| !a.is_empty() && !a.contains('"')) {
        rule.name = format!("From {addr}");
        rule.when = format!(r#"from-address:"{addr}""#);
    } else {
        rule.name = "New rule".into();
        let subject = row.subject.replace('"', "");
        if !subject.is_empty() { rule.when = format!(r#"subject:"{subject}""#); }
    }
    open_rules(gui, Some(rule));
}

/// Restart after an import. `notes` lists credentials the user must enter again.
pub fn import_complete(gui: &Gui, notes: Vec<String>) {
    if notes.is_empty() { return crate::system::begin_exit(gui, crate::system::Exit::Restart); }
    let g = gui.rc();
    thurn_app::runtime::spawn(async move {
        g.choose(g.main_frame().as_ref(), "Accounts imported. Some credentials need attention.", &notes.join("\n"), &["Restart"], None).await;
        crate::system::begin_exit(&g, crate::system::Exit::Restart);
    });
}

#[cfg(test)]
mod tests;
