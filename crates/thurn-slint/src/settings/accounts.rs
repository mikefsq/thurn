//! Pages of accounts, storage accounts and local archives.
use super::{area, config, fill_list, finish_save, form::{self, Edits, Form, Kind}, frame, leave, list, reload_config, say, show_account, window};
use crate::{Gui, screen};
use slint::{ComponentHandle, SharedString};
use std::{cell::RefCell, collections::HashMap, path::PathBuf, rc::Rc};
use thurn_app::{
    accounts::{self, AccountSettings, GoogleAccess, Leaf, Value},
    config::{Account, Auth, Config, DavAccount, DavKind, Provider},
    settings::{AcctType, oauth_in_use},
};
use thurn_store::store::{Store, verify::Verified};

mod archive;
mod auth;
mod google;
mod identities;
mod registration;
mod setup;
mod storage;
mod sync;
mod transfer;

pub use auth::sign_in;
pub use setup::setup;
pub use storage::{PREFIX as STORAGE_PREFIX, file_sharing};

screen!(crate::ui::settings => SetupWindow, SignInWindow, IdentityWindow, AuthWindow, PassphraseWindow, VerifyWindow, ArchiveWindow);

const PRIVACY_URL: &str = "https://www.6l6.us/thurn/privacy/";
const GRAPH: &str = "https://graph.microsoft.com";
const SECURITY: Kind = Kind::Choice(&["tls", "starttls", "plain"]);
const FOLDERS: [&str; 6] = ["inbox", "drafts", "sent", "junk", "trash", "archive"];

/// Parts of the shown page that are more than single fields.
#[derive(Default)]
struct Page {
    account: Option<Account>,
    google: Option<google::GoogleForm>,
    registration: Option<registration::Registration>,
    sync: Vec<sync::Quantity>,
    sharing: Option<storage::RuleForm>,
    storage: Option<thurn_mail::sharing::Settings>,
    /// Mail went out through Graph when the page opened.
    graph: Option<bool>,
    color: Option<String>,
    /// Maildir in use, and the parent folder without a setting.
    path: PathBuf,
    default_parent: PathBuf,
}

#[derive(Default)]
pub struct State {
    page: RefCell<Page>,
    after_sign_out: RefCell<Option<Account>>,
    checks: RefCell<HashMap<String, Rc<Verified>>>,
}

pub fn install(gui: &Rc<Gui>) {
    gui.commands.add("accounts-export", |g, _| transfer::export(g));
    gui.commands.add("accounts-import", |g, _| transfer::import(g));
    for (name, kind) in [("welcome-account", "account"), ("welcome-maildir", "local"), ("welcome-calendars", "calendars"), ("welcome-contacts", "contacts")] {
        gui.commands.add(name, move |g, _| setup(g, kind));
    }
}

pub fn connect(gui: &Gui, window: &area::SettingsWindow) {
    let on = |f: fn(&Gui)| { let g = gui.weak(); move || if let Some(g) = g.upgrade() { f(&g); } };
    let text = |f: fn(&Gui, &str)| { let g = gui.weak(); move |t: SharedString| if let Some(g) = g.upgrade() { f(&g, &t); } };
    let a = window.global::<area::Account>();
    a.on_sign_in(on(|g| if let Some(a) = saved_account(g) { sign_in(g, a); }));
    a.on_sign_out(on(|g| if let Some(a) = saved_account(g) { auth::sign_out(g, a, false); }));
    a.on_sign_in_again(on(auth::sign_in_again));
    a.on_change_auth(on(auth::change));
    a.on_add_storage(on(|g| leave(g, |g| setup::open(g, setup::Type::Storage, key(g)))));
    a.on_edit_storage(on(storage::edit_selected));
    a.on_stored_files(on(|g| leave(g, storage::stored_files)));
    a.on_open_account(text(|g, mail| { let mail = mail.to_owned(); leave(g, move |g| { fill_list(g, Some(&mail)); storage::focus_sharing(g); }); }));
    a.on_add_identity(on(identities::add));
    a.on_remove_identity(on(identities::remove));
    a.on_rename(on(rename));
    a.on_verify(on(archive::verify));
    a.on_convert(on(archive::convert));
    a.on_copy(|text| crate::clipboard::copy_text(&text));
    a.on_open_link(|url| open_link(&url));
    let g = gui.weak();
    window.global::<area::Form>().on_browse(move |key| {
        let Some(g) = g.upgrade() else { return };
        thurn_app::runtime::spawn(async move {
            let Some(path) = g.pick_folder(frame(&g).as_ref(), "Choose a mail folder", None).await else { return };
            g.settings.form.borrow_mut().set_text(&key, path.to_string_lossy());
            edited(&g, &key);
            super::changed(&g);
            refresh(&g);
        });
    });
}

/// Link names in the screens stand for addresses kept in Rust.
fn open_link(url: &str) {
    crate::system::open_uri(match url {
        "privacy" => PRIVACY_URL,
        "apple" => accounts::APPLE_ACCOUNT,
        "google-passwords" => accounts::GOOGLE_APP_PASSWORDS,
        url => url,
    });
}

fn key(gui: &Gui) -> Option<String> { gui.settings.account.borrow().clone() }

fn saved_account(gui: &Gui) -> Option<Account> {
    let key = key(gui)?;
    config(gui)?.accounts.into_iter().find(|a| a.name == key)
}

fn global(gui: &Gui, set: impl FnOnce(area::Account<'_>)) {
    if let Some(w) = window(gui) { set(w.global::<area::Account>()); }
}

fn refresh(gui: &Gui) {
    if let Some(w) = window(gui) { form::refresh(&w.global::<area::Form>()); }
}

/// Config edits as the thurn-app functions take them.
fn borrowed(edits: &Edits) -> Vec<(Vec<&str>, Value)> {
    edits.iter().map(|(path, value)| (path.iter().map(String::as_str).collect(), value.clone())).collect()
}

pub fn clear_checks(gui: &Gui) {
    gui.settings.accounts.checks.borrow_mut().clear();
    archive::show(gui);
}

pub fn load(gui: &Gui, key: &str) {
    let (Some(w), Some(cfg)) = (window(gui), config(gui)) else { return };
    let state = &gui.settings.accounts;
    state.page.replace(Default::default());
    let tabs = |titles: &[&str]| w.global::<area::Form>().set_tabs(list(titles.iter().map(|t| (*t).into())));
    let a = w.global::<area::Account>();
    a.set_id(key.into());
    if let Some(id) = key.strip_prefix(STORAGE_PREFIX) {
        a.set_page(area::AccountPageKind::Storage);
        tabs(&["File Storage"]);
        return storage::load(gui, &cfg, id);
    }
    a.set_page(area::AccountPageKind::Mail);
    tabs(&[]);
    let values = match AccountSettings::read(&gui.paths.config_file, key) {
        Ok(values) => values,
        Err(e) => return say(gui, &format!("Could not read settings: {e:#}"), true),
    };
    gui.settings.form.borrow_mut().field_or(&values, "display_name", Kind::Text, Some(key));
    if let Some(local) = cfg.local.iter().find(|l| l.name == key) {
        a.set_page(area::AccountPageKind::Local);
        a.set_path(local.path.to_string_lossy().as_ref().into());
        return tabs(&["Account"]);
    }
    if let Some(d) = cfg.dav.iter().find(|d| d.name == key) {
        a.set_page(area::AccountPageKind::Dav);
        tabs(&["Account"]);
        load_dav(gui, &a, &cfg, d, &values);
    } else if let Some(acct) = cfg.accounts.iter().find(|a| a.name == key) {
        let sync = (!acct.mail_archived).then_some("Sync");
        tabs(&["Account", "Servers", "Identities", "Folders", "Services"].into_iter().chain(sync).chain(["Advanced"]).collect::<Vec<_>>());
        load_mail(gui, &a, &cfg, acct, &values);
    }
    stored_secrets(gui, key);
}

/// Ask secure storage off the main thread which passwords it holds.
fn stored_secrets(gui: &Gui, key: &str) {
    let wanted = gui.settings.form.borrow().stored_secrets();
    if wanted.is_empty() { return; }
    let (g, key) = (gui.weak(), key.to_owned());
    thurn_app::runtime::spawn(async move {
        let name = key.clone();
        let found = thurn_app::jobs::work("secrets", move || wanted.into_iter()
            .filter(|(_, kind)| thurn_auth::secrets::contains(kind, &name)).collect::<Vec<_>>()).await;
        let (Some(g), Ok(found)) = (g.upgrade(), found) else { return };
        if self::key(&g).as_deref() != Some(&key) { return; }
        for (field, _) in found { g.settings.form.borrow_mut().set_hint(&field, "(unchanged)"); }
        refresh(&g);
    });
}

fn load_dav(gui: &Gui, a: &area::Account<'_>, cfg: &Config, d: &DavAccount, values: &AccountSettings) {
    a.set_type_label(d.kind.label().into());
    a.set_dav_contacts(d.kind == DavKind::Carddav);
    a.set_has_oauth(d.oauth_account.is_some());
    let mut form = gui.settings.form.borrow_mut();
    form.field(values, "enabled", Kind::CheckOn);
    for key in ["url", "user", "password_cmd"] { form.field(values, key, Kind::Text); }
    form.field(values, "password", Kind::Secret);
    form.field(values, "allowed_origins", Kind::List);
    if d.oauth_account.is_some() {
        form.field(values, "oauth_account", Kind::Options).options(cfg.accounts.iter().map(|a| a.name.clone()).collect(),
            std::iter::once("None").chain(cfg.accounts.iter().map(Account::label)));
    }
    if d.kind == DavKind::Caldav { invitations(&mut form, cfg, values, "mail_accounts", &d.name); }
}

/// Mail accounts whose invitations go to this calendar account.
fn invitations(form: &mut Form, cfg: &Config, values: &AccountSettings, key: &str, own: &str) {
    let saved = values.get(&key.split('.').collect::<Vec<_>>()).unwrap_or_default();
    let mut chosen: Vec<_> = saved.split(", ").filter(|n| cfg.accounts.iter().any(|a| a.name == *n)).map(str::to_owned).collect();
    chosen.sort();
    let items = cfg.accounts.iter().filter(|a| a.name != own || chosen.contains(&a.name)).map(|a| (a.name.clone(), a.label().to_owned())).collect();
    form.field(values, key, Kind::Picks).picks(items, &chosen).hint("Choose mail accounts…");
}

fn load_mail(gui: &Gui, a: &area::Account<'_>, cfg: &Config, acct: &Account, values: &AccountSettings) {
    let name = acct.name.as_str();
    let kind = AcctType::of(acct);
    let (google, microsoft) = (kind == AcctType::Gmail, kind == AcctType::Microsoft);
    let google_password = google && matches!(acct.auth, Auth::Password { .. });
    let signed_in = acct.oauth_provider().is_some() && thurn_app::oauth::signed_in(acct, &gui.paths);
    let access = GoogleAccess::of(acct);
    a.set_type(match kind {
        AcctType::Imap => area::AccountType::Imap,
        AcctType::Gmail => area::AccountType::Google,
        AcctType::ICloud => area::AccountType::Icloud,
        AcctType::Microsoft => area::AccountType::Microsoft,
        AcctType::Jmap => area::AccountType::Jmap,
    });
    a.set_type_label(kind.label().into());
    a.set_archived(acct.mail_archived);
    a.set_mail_enabled(acct.mail_enabled);
    a.set_show_sign_in(acct.oauth_provider().is_some() && (signed_in || !google || oauth_in_use(cfg, acct)));
    a.set_signed_in(signed_in);
    a.set_receives_graph(acct.receives_graph());
    a.set_has_imap(acct.imap.is_some());
    a.set_has_jmap(acct.jmap.is_some());
    a.set_can_change_auth(acct.is_jmap() || acct.fastmail_server());
    a.set_sign_in_kind(match &acct.auth {
        _ if google => area::SignInKind::Google,
        Auth::Oauth2 { .. } => area::SignInKind::Oauth,
        Auth::Token { .. } => area::SignInKind::Token,
        Auth::Password { .. } => area::SignInKind::Password,
    });
    let service = |jmap| if google_password { area::ServiceKind::Google } else if jmap { area::ServiceKind::Jmap }
        else if microsoft { area::ServiceKind::Microsoft } else { area::ServiceKind::Dav };
    a.set_contacts(service(acct.jmap_contacts()));
    a.set_calendars(service(acct.jmap_calendars()));
    a.set_google_contacts(!google_password && access.contacts);
    a.set_google_calendars(!google_password && access.calendar);
    a.set_google_tasks(access.tasks);
    a.set_invitations(!google_password && !acct.jmap_calendars());
    a.set_tasks_password(acct.fastmail_server() && acct.jmap_calendars());
    a.set_tasks_note(if microsoft { "Microsoft To Do · Save and sign in again to grant Tasks access." }
        else if acct.fastmail_server() { "CalDAV tasks · Save and sign in again or enter a separate app password." }
        else if acct.is_jmap() && (acct.jmap_calendars() || acct.cal.is_none()) { "Requires JMAP Tasks support on the server." }
        else { "Uses the CalDAV connection above. Upgraded Apple Reminders are separate." }.into());

    let folders = gui.store.selectable_folder_names(name).unwrap_or_default();
    let mut page = Page { account: Some(acct.clone()), color: values.get(&["color"]), ..Default::default() };
    let mut guard = gui.settings.form.borrow_mut();
    let form = &mut *guard;
    form.extra("color").starts_as(page.color.clone().unwrap_or_else(|| cfg.account_color(name))).starts_on(page.color.is_none());
    form.field(values, "enabled", Kind::CheckOn);
    if !acct.mail_archived {
        form.field(values, "mail_enabled", Kind::CheckOn);
        page.sharing = storage::load_rule(gui, a, form, name);
    }

    if microsoft {
        page.graph = Some(acct.sends_through_graph());
        form.extra("graph.send").at(i32::from(!acct.sends_through_graph()));
        form.extra("graph.server").starts_as(GRAPH);
    }
    let incoming: &[&str] = if acct.jmap.is_some() { &["jmap.url", "jmap.user"] } else if acct.imap.is_some() { &["imap.host", "imap.user"] } else { &[] };
    for key in incoming.iter().chain(&["smtp.host", "smtp.user"]) { form.field(values, key, Kind::Text); }
    for (key, on) in [("imap", acct.jmap.is_none() && acct.imap.is_some()), ("smtp", true)] {
        if !on { continue; }
        form.field(values, &format!("{key}.port"), Kind::Port("Port"));
        form.field(values, &format!("{key}.security"), SECURITY);
    }
    form.field(values, "smtp.save_sent", Kind::Choice(&["auto", "client", "server"]));
    match &acct.auth {
        _ if google => page.google = Some(google::GoogleForm::load(gui, a, form, cfg, acct, values, signed_in)),
        Auth::Oauth2 { provider, .. } => {
            a.set_provider(match provider {
                Provider::Microsoft => area::OAuthProvider::Microsoft,
                Provider::Google => area::OAuthProvider::Google,
                Provider::Fastmail => area::OAuthProvider::Fastmail,
            });
            page.registration = Some(registration::Registration::load(form, "auth", *provider, Some(values)));
        }
        Auth::Token { .. } => {
            form.field(values, "auth.token", Kind::Secret);
            form.field(values, "auth.token_cmd", Kind::Text);
        }
        Auth::Password { .. } => {
            form.field(values, "auth.password", Kind::Secret);
            form.field(values, "auth.password_cmd", Kind::Text);
        }
    }

    identities::load(gui, a, form, cfg, acct, values);

    for role in FOLDERS {
        let key = format!("folders.{role}");
        let now = gui.store.special_folder(name, role).ok().flatten().map_or_else(|| "none found".into(), |(_, n)| format!("now {n}"));
        let mut names = folders.clone();
        if let Some(saved) = values.get(&["folders", role]).filter(|s| !names.contains(s)) { names.push(saved); }
        let labels: Vec<_> = std::iter::once(format!("detected ({now})")).chain(names.iter().cloned()).collect();
        form.field(values, &key, Kind::Options).options(names, labels);
    }

    for (key, jmap, set) in [("dav", acct.jmap_contacts(), acct.dav.is_some()), ("cal", acct.jmap_calendars(), acct.cal.is_some())] {
        if google_password { continue; }
        let sub = |name: &str| format!("{key}.{name}");
        if !google { form.field(values, &sub("enabled"), if jmap || set { Kind::CheckOn } else { Kind::Check }); }
        if jmap || microsoft { continue; }
        form.field(values, &sub("url"), Kind::Text);
        form.field(values, &sub("allowed_origins"), Kind::List);
        if google { continue; }
        for name in ["user", "password_cmd"] { form.field(values, &sub(name), Kind::Text); }
        form.field(values, &sub("password"), Kind::Secret);
    }
    if !google { form.field(values, "tasks_enabled", if acct.tasks_enabled() { Kind::CheckOn } else { Kind::Check }); }
    if acct.fastmail_server() && acct.jmap_calendars() { form.field(values, "cal.password", Kind::Secret); }
    if !google_password && !acct.jmap_calendars() { invitations(form, cfg, values, "cal.mail_accounts", name); }

    if !acct.mail_archived {
        page.sync = sync::load(form, acct, values, &folders);
        a.set_sync_summary(sync::summary(&page.sync, form).into());
    }

    form.field(values, "trusted_auth", Kind::Text);
    if !acct.mail_archived { location(gui, a, form, &mut page, acct, values); }
    others(a, form, kind, acct, values);
    drop(guard);
    gui.settings.accounts.page.replace(page);
    archive::show(gui);
    move_note(gui);
}

/// The path shown stays the one in use until a move has finished.
fn location(gui: &Gui, a: &area::Account<'_>, form: &mut Form, page: &mut Page, acct: &Account, values: &AccountSettings) {
    let default = gui.paths.mail();
    let configured = acct.mail_dir.as_deref().map(str::trim).filter(|s| !s.is_empty()).map_or_else(|| default.clone(), thurn_base::expand_home);
    let own = acct.maildir_leaf();
    let active = gui.cfg().accounts.iter().any(|a| a.name == acct.name);
    let current = if active { gui.store.root(&acct.name) } else { configured.clone() };
    page.path = current.join(&own);
    a.set_path(page.path.to_string_lossy().as_ref().into());
    a.set_path_ready(active && current == configured);
    a.set_pending_path(if current == configured { "".into() } else { configured.join(&own).to_string_lossy().as_ref().into() });
    a.set_parent_hint(slint::format!("Default: {}", default.display()));
    a.set_renaming(false);
    a.set_can_rename(false);
    page.default_parent = default;
    form.extra("maildir").starts_as(leaf(&page.path));
    form.field(values, "mail_dir", Kind::Dir);
}

fn leaf(path: &std::path::Path) -> &str { path.file_name().and_then(|n| n.to_str()).unwrap_or_default() }

fn move_note(gui: &Gui) {
    let page = gui.settings.accounts.page.borrow();
    if page.path.as_os_str().is_empty() { return; }
    let parent = {
        let form = gui.settings.form.borrow();
        match form.text("mail_dir").trim() { "" => page.default_parent.clone(), text => thurn_base::expand_home(text) }
    };
    let target = parent.join(page.path.file_name().unwrap_or_default());
    let note = if target == page.path { "Changing the parent folder moves this account’s mail when you save.".into() }
        else { slint::format!("Save moves this account’s mail to {}. Large moves can take a while.", target.display()) };
    drop(page);
    global(gui, |a| a.set_move_note(note));
}

/// Settings in config.toml that no other control shows.
fn others(a: &area::Account<'_>, form: &mut Form, kind: AcctType, acct: &Account, values: &AccountSettings) {
    let password = matches!(acct.auth, Auth::Password { .. });
    let hidden = |p: &[String]| {
        let path: Vec<&str> = p.iter().map(String::as_str).collect();
        kind == AcctType::Gmail && (password && matches!(path[0], "cal" | "dav") || google::manages(&path))
            || matches!(acct.auth, Auth::Oauth2 { .. }) && registration::manages(&path)
            || acct.mail_archived && matches!(path[0], "mail_enabled" | "mail_dir")
            || matches!(path[..], ["mail_archived" | "maildir_name" | "id" | "name" | "identity" | "sync", ..]
                | ["dav" | "cal", "jmap"] | ["auth", "method" | "provider"])
    };
    let rest: Vec<_> = values.leaves().into_iter()
        .filter(|(p, _)| !hidden(p) && !form.has(p) && (p.as_slice() != ["color"])).collect();
    let mut shown = vec![];
    for (path, leaf) in rest {
        let key = path.join(".");
        form.field(values, &key, match leaf {
            Leaf::Bool => Kind::Check,
            Leaf::Int => Kind::Int,
            Leaf::Float => Kind::Number,
            Leaf::List => Kind::List,
            Leaf::Str => Kind::Text,
        });
        shown.push(area::OtherSetting { label: key.as_str().into(), key: key.into(), check: leaf == Leaf::Bool });
    }
    a.set_others(list(shown));
}

/// Fields that follow the one the user changed.
pub fn edited(gui: &Gui, key: &str) {
    {
        let page = gui.settings.accounts.page.borrow();
        let mut form = gui.settings.form.borrow_mut();
        if let Some(google) = &page.google { google.edited(&mut form, key); }
        if page.sharing.is_some() { storage::rule_edited(&mut form, key); }
        if let Some(saved) = &page.storage { storage::edited(&mut form, saved, key); }
    }
    match key {
        "mail_dir" => move_note(gui),
        "maildir" => {
            let next = gui.settings.form.borrow().text(key).to_owned();
            let can = !next.trim().is_empty() && leaf(&gui.settings.accounts.page.borrow().path) != next;
            global(gui, |a| a.set_can_rename(can));
        }
        key if key.starts_with("sync.") => {
            let page = gui.settings.accounts.page.borrow();
            sync::edited(&page.sync, &mut gui.settings.form.borrow_mut(), key);
            let summary = sync::summary(&page.sync, &gui.settings.form.borrow());
            drop(page);
            global(gui, |a| a.set_sync_summary(summary.into()));
        }
        _ => {}
    }
}

/// Config edits of the page, and whether a sign-in changed.
fn edits(gui: &Gui) -> anyhow::Result<(Edits, bool)> {
    let page = gui.settings.accounts.page.borrow();
    let form = gui.settings.form.borrow();
    let mut edits = sync::edits(&page.sync, &form)?;
    let mut credentials = false;
    if let Some(r) = &page.registration {
        r.edits(&form, &mut edits)?;
        credentials |= r.changed(&form);
    }
    if let Some(g) = &page.google {
        g.edits(&form, &mut edits)?;
        credentials |= g.registration_changed(&form);
    }
    edits.extend(form.edits().map_err(anyhow::Error::msg)?);
    if form.changed("color") {
        let color = form.text("color").to_ascii_lowercase();
        match (form.on("color"), &page.color) {
            (true, Some(_)) => edits.push((vec!["color".into()], Value::Remove)),
            (false, saved) if saved.as_deref().map(str::to_ascii_lowercase).as_ref() != Some(&color) => edits.push((vec!["color".into()], Value::Str(color))),
            _ => {}
        }
    }
    if let Some(initial) = page.graph {
        let graph = form.index("graph.send") == 0;
        let smtp = !form.text("smtp.host").trim().is_empty();
        anyhow::ensure!(graph || smtp, "Enter an SMTP server to send via SMTP.");
        let implicit = initial && page.account.as_ref().and_then(|a| a.graph.as_ref()).is_none_or(|g| !g.send);
        if graph != initial || implicit && smtp { edits.push((vec!["graph".into(), "send".into()], Value::Bool(graph))); }
    }
    Ok((edits, credentials))
}

pub fn save(gui: &Gui) {
    if gui.settings.accounts.page.borrow().storage.is_some() { return storage::save(gui); }
    let Some(name) = key(gui) else { return };
    let (edits, mut credentials) = match edits(gui) {
        Ok(found) => found,
        Err(e) => return say(gui, &e.to_string(), true),
    };
    let passwords = gui.settings.form.borrow().passwords();
    credentials |= !passwords.is_empty();
    let sharing = gui.settings.accounts.page.borrow().sharing.as_ref().and_then(|rule| rule.change(&gui.settings.form.borrow()));
    if let Some((_, value)) = edits.iter().find(|(path, _)| path == &["mail_dir"]) {
        clear_checks(gui);
        let parent = match value { Value::Str(path) => thurn_base::expand_home(path), _ => gui.paths.mail() };
        super::moving_mail(gui);
        return gui.change_storage(move |paths| {
            Store::check_maildir_parent(paths, &name, &parent)?;
            accounts::update_settings(paths, &name, &borrowed(&edits), sharing.as_ref(), &passwords).map(|_| None)
        });
    }
    if edits.is_empty() && sharing.is_none() && passwords.is_empty() {
        show_account(gui, &name);
        say(gui, "nothing changed", false);
        return finish_save(gui);
    }
    let cfg = match accounts::update_settings(&gui.paths, &name, &borrowed(&edits), sharing.as_ref(), &passwords) {
        Ok(cfg) => cfg,
        Err(e) => return say(gui, &format!("Not saved: {e:#}"), true),
    };
    clear_checks(gui);
    fill_list(gui, Some(&name));
    super::say_applied(gui);
    match (edits.is_empty(), credentials) {
        (true, true) => super::reconnect(gui),
        (true, false) => reload_config(gui),
        _ => super::apply(gui, cfg, credentials),
    }
    finish_save(gui);
}

/// Use a config that setup or an account dialog wrote.
fn account_saved(gui: &Gui, cfg: Config) {
    clear_checks(gui);
    say(gui, "Settings applied.", false);
    super::apply(gui, cfg, false);
}

fn rename(gui: &Gui) {
    let Some(name) = key(gui) else { return };
    let old = gui.settings.accounts.page.borrow().path.clone();
    let next = gui.settings.form.borrow().text("maildir").to_owned();
    global(gui, |a| a.set_renaming(true));
    say(gui, "Renaming Maildir…", false);
    let g = gui.rc();
    thurn_app::runtime::spawn(async move {
        let (paths, account) = (g.paths.clone(), name.clone());
        let result = thurn_app::jobs::work("rename", move || Store::rename_maildir(&paths, &account, &old, &next)).await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Maildir rename was interrupted.")));
        global(&g, |a| a.set_renaming(false));
        let path = match result {
            Ok(path) => path,
            Err(e) => return say(&g, &format!("{e:#}"), true),
        };
        reload_config(&g);
        g.engine.refresh_maildir_watches();
        clear_checks(&g);
        if key(&g).as_deref() == Some(&name) {
            g.settings.form.borrow_mut().restart("maildir", leaf(&path));
            let text: SharedString = path.to_string_lossy().as_ref().into();
            g.settings.accounts.page.borrow_mut().path = path;
            global(&g, |a| { a.set_path(text); a.set_can_rename(false); });
            move_note(&g);
            refresh(&g);
            super::changed(&g);
        }
        say(&g, "Maildir renamed.", false);
    });
}

pub fn test(gui: &Gui) {
    if super::dirty(gui) { return leave(gui, |g| test(g)); }
    if gui.settings.accounts.page.borrow().storage.is_some() { return storage::run(gui, true); }
    let (Some(name), Some(cfg)) = (key(gui), config(gui)) else { return };
    let dav = cfg.dav.iter().any(|d| d.name == name);
    let Ok(acct) = (if dav { cfg.pim_account(&name) } else { cfg.account(&name).cloned() }) else {
        return say(gui, "choose an account to test", false);
    };
    say(gui, "testing… (saved settings)", false);
    let (g, paths) = (gui.weak(), gui.paths.clone());
    thurn_app::runtime::spawn(async move {
        let result = thurn_app::jobs::work("test", move || if dav { test_dav(&acct, &paths) } else { test_mail(&acct, &paths) }).await;
        let Some(g) = g.upgrade().filter(|g| key(g).as_deref() == Some(&name)) else { return };
        let (text, failed) = result.unwrap_or_else(|e| (e, true));
        say(&g, &text, failed);
    });
}

fn test_dav(acct: &Account, paths: &thurn_base::Paths) -> (String, bool) {
    use thurn_net::dav::Kind::{Calendars, Contacts};
    let result = thurn_mail::send::block_on(async {
        let (dav, kind) = match (&acct.dav, &acct.cal) {
            (Some(d), _) => (d, Contacts),
            (_, Some(d)) => (d, Calendars),
            _ => anyhow::bail!("nothing to test"),
        };
        let found = thurn_pim::addressbook::client_for(acct, paths, dav, kind).await?.collections(kind).await?;
        Ok(format!("OK: {}", found.iter().map(|c| c.name.clone()).collect::<Vec<_>>().join(", ")))
    });
    match result { Ok(text) => (text, false), Err(e) => (format!("{e:#}"), true) }
}

fn test_mail(acct: &Account, paths: &thurn_base::Paths) -> (String, bool) {
    let results = thurn_mail::send::block_on(accounts::test(acct, paths));
    let failed = results.iter().any(|(_, r)| r.is_err());
    let text: Vec<_> = results.into_iter().map(|(what, r)| match r {
        Ok(_) => format!("{what}: OK"),
        Err(e) => format!("{what}: {e:#}"),
    }).collect();
    (text.join("   ·   "), failed)
}

pub fn remove(gui: &Gui) {
    let Some(name) = key(gui).filter(|n| !n.is_empty()) else { return say(gui, "choose an account to remove", false) };
    if let Some(id) = name.strip_prefix(STORAGE_PREFIX) { return storage::remove(gui, id); }
    let (cfg, removal) = match accounts::Removal::review(&gui.paths, &gui.store, &name) {
        Ok(found) => found,
        Err(e) => return say(gui, &format!("Cannot review removal: {e:#}"), true),
    };
    let acct = cfg.account(&name).ok();
    let mail = acct.filter(|a| !a.mail_archived);
    let mut detail = if let Some(local) = cfg.local.iter().find(|l| l.name == name) {
        format!("Thurn clears the archive index. All Maildir files stay at {}.", local.path.display())
    } else {
        "Removes saved sign-ins, the local index, cached contacts and calendars, and pending changes. Server data, shared files and local archives stay in place.".to_owned()
    };
    if let Some(acct) = mail {
        let Some(path) = &removal.path else { return say(gui, "Unable to verify the Maildir location.", true) };
        detail.push_str(&format!("\n\nScheduled sends to cancel: {}. Other outbox records to clear: {}.\n\nMaildir: {}\nRemove keeps this folder. Remove and Delete Maildir permanently deletes it and local outbox recovery copies.",
            removal.scheduled, removal.recovery, path.display()));
        if acct.mail_enabled {
            detail.push_str("\n\nThis cache may be incomplete. To keep a full archive, cancel and choose Advanced → Verify Mail for Archiving.");
        }
    }
    if let Some(provider) = acct.and_then(Account::oauth_provider) {
        detail.push_str("\n\n");
        detail.push_str(thurn_app::oauth::sign_out_notice(provider));
    }
    let title = format!("Remove {} from Thurn?", cfg.account_label(&name));
    let buttons: &[&str] = if mail.is_some() { &["Cancel", "Remove", "Remove and Delete Maildir"] } else { &["Cancel", "Remove"] };
    let g = gui.rc();
    thurn_app::runtime::spawn(async move {
        let choice = g.choose(frame(&g).as_ref(), &title, &detail, buttons, None).await;
        if choice == 0 { return; }
        clear_checks(&g);
        g.change_storage(move |paths| removal.apply(paths, choice == 2));
    });
}

pub fn add(gui: &Gui) { setup::open(gui, setup::Type::Choose, None); }

pub fn take_sign_in(gui: &Gui) -> Option<Account> { gui.settings.accounts.after_sign_out.take() }

pub fn needs_sign_in(gui: &Gui) -> bool { gui.settings.accounts.page.borrow().google.as_ref().is_some_and(|g| g.needs_sign_in) }

/// Open the Servers tab, and the sign-in when asked.
pub fn repair(gui: &Gui, account: &str, sign_in: bool) {
    super::show(gui, "");
    let key = account.to_owned();
    leave(gui, move |g| {
        let Some(cfg) = config(g) else { return say(g, "Reload the account settings and try again.", true) };
        let Ok(acct) = cfg.account(&key) else { return say(g, "The account has changed. Reload settings and try again.", true) };
        fill_list(g, Some(&key));
        super::set_tab(g, "Servers");
        if sign_in && acct.oauth_provider().is_some() { self::sign_in(g, acct.clone()); }
    });
}

#[cfg(test)]
mod tests;
