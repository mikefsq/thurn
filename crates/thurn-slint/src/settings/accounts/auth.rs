//! Browser sign-in, sign-out and the choice of authentication.
use super::{Account, AccountSettings, Form, Provider, accounts, area, config, fill_list, form, frame, key, registration::Registration, say, saved_account, show_account};
use crate::Gui;
use slint::ComponentHandle;
use std::{cell::RefCell, rc::Rc};
use thurn_app::oauth;

pub fn open_browser(url: &str) {
    // Tests answer on the loopback address themselves.
    if cfg!(test) { return; }
    oauth::open_browser(url);
}

pub fn sign_out(gui: &Gui, acct: Account, again: bool) {
    if super::super::dirty(gui) { return say(gui, "Save or revert your changes before signing out.", true); }
    let Some(provider) = acct.oauth_provider() else { return };
    let extra = if again { " If you cancel the new sign-in, you’ll stay signed out." } else { "" };
    let detail = format!("Your settings and local mail will stay on this device. Linked services will also sign out. {}{extra}", oauth::sign_out_notice(provider));
    let g = gui.rc();
    gui.confirm_in(frame(gui).as_ref(), &format!("Sign out of {}?", acct.label()), &detail,
        if again { "Sign Out and Sign In Again" } else { "Sign Out" }, move || {
            if g.engine.applying.get() { return; }
            let name = acct.name.clone();
            g.settings.accounts.after_sign_out.replace(again.then_some(acct));
            g.change_storage(move |paths| accounts::credentials::sign_out(paths, &name));
        });
}

/// Ask for the sending route chosen on this page too.
pub fn sign_in_again(gui: &Gui) {
    let route = {
        let (page, form) = (gui.settings.accounts.page.borrow(), gui.settings.form.borrow());
        if page.registration.as_ref().is_some_and(|r| r.changed(&form)) {
            drop((page, form));
            return say(gui, "Save the OAuth registration changes before signing in again.", true);
        }
        page.graph.map(|_| form.index("graph.send") == 0)
    };
    let Some(mut acct) = saved_account(gui) else { return };
    if let Some(send) = route { acct.graph = Some(thurn_app::config::GraphMail { send, receive: acct.receives_graph() }); }
    sign_in(gui, acct);
}

pub fn sign_in(gui: &Gui, acct: Account) {
    let Some(parent) = frame(gui) else { return };
    if super::super::dirty(gui) { return say(gui, "Save or revert your changes before signing in.", true); }
    if oauth::requires_sign_out(&acct, &gui.paths) { return sign_out(gui, acct, true); }
    let cfg = config(gui);
    let request = match oauth::begin(&acct, false, cfg.as_ref().unwrap_or(&gui.cfg())) {
        Ok(r) => r,
        Err(e) => return say(gui, &format!("{e:#}"), true),
    };
    let Ok(dialog) = area::SignInWindow::new() else { return };
    open_browser(&request.url);
    dialog.set_user(acct.user().into());
    dialog.set_url(request.url.as_str().into());
    let url = request.url.clone();
    dialog.on_reopen(move || open_browser(&url));
    let opened = gui.open_modal(&dialog, Some(&parent));
    let (g, f, name) = (gui.weak(), Rc::downgrade(&opened), acct.name.clone());
    dialog.on_retry(move || {
        let (Some(g), Some(f)) = (g.upgrade(), f.upgrade()) else { return };
        f.close();
        if let Some(acct) = config(&g).and_then(|c| c.account(&name).cloned().ok()) { sign_in(&g, acct); }
    });
    let cancel = request.cancellation();
    opened.on_closed(move || cancel.cancel());
    let (g, paths, name) = (gui.rc(), gui.paths.clone(), acct.name.clone());
    thurn_app::runtime::spawn(async move {
        let result = thurn_app::jobs::work("sign-in", move || oauth::finish(&acct, &paths, request, None)).await
            .unwrap_or_else(|e| Err(anyhow::anyhow!(e)));
        // A late answer belongs to a sign-in the user gave up.
        if !opened.is_open() { return; }
        match result {
            Err(e) => dialog.set_failure(slint::format!("{e:#}")),
            Ok(warning) => {
                opened.close();
                fill_list(&g, Some(&name));
                super::super::reconnect(&g);
                match warning {
                    Some(warning) => g.alert_in(frame(&g).as_ref(), warning, ""),
                    None => say(&g, "Signed in.", false),
                }
            }
        }
    });
}

pub fn change(gui: &Gui) {
    let (Some(name), Some(acct), Ok(dialog)) = (key(gui), saved_account(gui), area::AuthWindow::new()) else { return };
    let mut choices = vec![];
    if acct.fastmail_server() { choices.push(("Sign in with Fastmail", "oauth2")); }
    if !acct.fastmail_server() || !acct.is_jmap() && !acct.jmap_contacts() && !acct.jmap_calendars() { choices.push(("Password or app password", "password")); }
    if acct.is_jmap() && acct.smtp.is_none() { choices.push(("API token", "token")); }
    dialog.set_methods(super::list(choices.iter().map(|c| c.0.into())));
    let mut form = Form::default();
    form.extra("method");
    form.extra("credential");
    let values = AccountSettings::read(&gui.paths.config_file, &name).unwrap_or_default();
    let registration = Registration::load(&mut form, "auth", Provider::Fastmail, Some(&values));
    let form = Rc::new(RefCell::new(form));
    let methods: Vec<_> = choices.iter().map(|c| c.1).collect();
    let explain = {
        let (d, form, methods) = (dialog.as_weak(), Rc::downgrade(&form), methods.clone());
        move || {
            let (Some(d), Some(form)) = (d.upgrade(), form.upgrade()) else { return };
            let method = methods[form.borrow().index("method") as usize];
            d.set_oauth(method == "oauth2");
            d.set_caption(match method {
                "oauth2" => "Sign in with Fastmail in your browser.",
                "token" => "API token",
                _ => "Password or app password",
            }.into());
        }
    };
    explain();
    form::wire(&dialog.global::<area::Form>(), &form, move |key| if key == "method" { explain() });
    form::refresh(&dialog.global::<area::Form>());
    let opened = Rc::downgrade(&gui.open_modal(&dialog, frame(gui).as_ref()));
    let (g, d) = (gui.weak(), dialog.as_weak());
    dialog.on_save(move || {
        let (Some(g), Some(d), Some(opened)) = (g.upgrade(), d.upgrade(), opened.upgrade()) else { return };
        let method = methods[form.borrow().index("method") as usize];
        let credential = if method == "oauth2" { registration.values(&form.borrow()).map(|[id, _]| id.unwrap_or_default()) }
            else { Ok(form.borrow().text("credential").to_owned()) };
        match credential.and_then(|c| accounts::change_mail_auth(&g.paths.config_file, &name, method, &c)) {
            Err(e) => d.set_message(slint::format!("{e:#}")),
            Ok(cfg) => {
                opened.close();
                show_account(&g, &name);
                let acct = cfg.account(&name).cloned();
                super::account_saved(&g, cfg);
                if method == "oauth2" && let Ok(acct) = acct { sign_in(&g, acct); }
            }
        }
    });
}

pub fn clear_local_data(gui: &Gui) {
    if super::super::dirty(gui) { return say(gui, "Save or revert changes before deleting local account data.", true); }
    let Some(acct) = saved_account(gui) else { return };
    let (cfg, removal) = match accounts::Removal::review(&gui.paths, &gui.store, &acct.name) {
        Ok(review) => review,
        Err(e) => return say(gui, &format!("Cannot review local data: {e:#}"), true),
    };
    let mut detail = format!("The account stays configured but will be disabled and signed out. This permanently deletes its local mail, drafts, outbox recovery copies, contacts, calendars, tasks and pending changes, plus saved sign-in tokens and passwords. Google data, other accounts, shared files and local archives are unchanged.\n\nScheduled sends to cancel: {}. Other outbox records to clear: {}.", removal.scheduled, removal.recovery);
    if let Some(path) = &removal.path { detail.push_str(&format!("\n\nMaildir: {}", path.display())); }
    detail.push_str("\n\nOAuth client registration is kept. To use this account again, enable it and sign in or enter its app password.");
    let g = gui.rc();
    gui.confirm_in(frame(gui).as_ref(), &format!("Sign out and delete local data for {}?", cfg.account_label(&acct.name)),
        &detail, "Sign Out and Delete Local Data", move || {
            if g.engine.applying.get() { return; }
            super::clear_checks(&g);
            g.settings.accounts.after_sign_out.take();
            g.change_storage(move |paths| removal.clear_local_data(paths));
        });
}
