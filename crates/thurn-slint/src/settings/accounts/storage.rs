//! S3 storage accounts, and which one each mail account shares files through.
use super::{Config, Form, area, config, fill_list, finish_save, form, frame, global, key, leave, list, say, setup, window};
use crate::Gui;
use slint::ComponentHandle;
use thurn_app::stored_files::{first_region, preset, provider_of, submit};
use thurn_mail::sharing::{Accounts, Mode, Rule, Settings as Bucket};

pub const PREFIX: &str = "#file-storage:";
pub const TESTED: &str = "Bucket listing succeeded. Upload and delete permissions were not tested.";

/// Connection fields of one bucket. Add Account uses them too.
pub fn fields(form: &mut Form, bucket: &Bucket) {
    for (key, value) in [("name", &bucket.name), ("region", &bucket.region), ("endpoint", &bucket.endpoint),
        ("bucket", &bucket.bucket), ("access", &bucket.access_key), ("prefix", &bucket.prefix)] {
        form.extra(&format!("storage.{key}")).starts_as(value.as_str());
    }
    form.extra("storage.provider").at(provider_of(bucket) as i32);
    form.extra("storage.secret");
    form.extra("storage.read_only").starts_on(bucket.read_only);
    form.extra("storage.include_sha256").starts_on(bucket.include_sha256);
    form.extra("storage.tasks_database").starts_on(bucket.tasks_database);
    let policy = bucket.sharing.clone().unwrap_or_default();
    form.extra("storage.policy_managed").starts_on(bucket.sharing.is_some());
    form.extra("storage.mode").at(policy.mode as i32);
    form.extra("storage.threshold").at(bucket.threshold_mb as i32);
    form.extra("storage.days").at(bucket.days as i32);
    form.extra("storage.accounts").picks(vec![("*".into(), "All Accounts".into())],
        &if policy.all_accounts { vec!["*".into()] } else { policy.accounts });
    secret_hint(form, bucket);
}

fn secret_hint(form: &mut Form, saved: &Bucket) {
    if saved.access_key.is_empty() { return; }
    let keep = saved.can_keep_secret(form.text("storage.endpoint"), form.text("storage.region"), form.text("storage.access"));
    form.set_hint("storage.secret", if keep { "Leave blank to keep the saved key" } else { "Re-enter the secret key" });
}

pub fn edited(form: &mut Form, saved: &Bucket, key: &str) {
    let provider = form.index("storage.provider") as u32;
    if key == "storage.provider" { form.set_text("storage.region", first_region(provider)); }
    if key == "storage.provider" || key == "storage.region" && provider != 3 {
        let endpoint = preset(provider, form.text("storage.region").trim());
        form.set_text("storage.endpoint", endpoint);
    }
    if key == "storage.accounts" { account_hint(form); }
    secret_hint(form, saved);
}

pub fn values(form: &Form, id: &str) -> Bucket {
    let text = |key: &str| form.text(&format!("storage.{key}")).trim().to_owned();
    Bucket {
        id: id.into(),
        name: text("name"),
        enabled: true,
        region: text("region"),
        endpoint: text("endpoint").trim_end_matches('/').into(),
        bucket: text("bucket"),
        access_key: text("access"),
        prefix: text("prefix").trim_matches('/').into(),
        read_only: form.on("storage.read_only"),
        include_sha256: form.on("storage.include_sha256"),
        tasks_database: form.on("storage.tasks_database"),
        threshold_mb: form.index("storage.threshold") as u32,
        days: form.index("storage.days") as u32,
        sharing: (form.on("storage.policy_managed") || ["storage.accounts", "storage.mode", "storage.threshold", "storage.days"]
            .iter().any(|key| form.changed_field(key))).then(|| thurn_mail::sharing::StoragePolicy {
                mode: [Mode::Disabled, Mode::Ask, Mode::Automatic, Mode::Manual][form.index("storage.mode") as usize],
                all_accounts: form.chosen("storage.accounts").iter().any(|s| s == "*"),
                accounts: form.chosen("storage.accounts").iter().filter(|s| *s != "*").cloned().collect(),
            }),
    }
}

pub fn load(gui: &Gui, cfg: &Config, id: &str) {
    let accounts = match Accounts::load(&gui.paths) {
        Ok(a) => a,
        Err(e) => return say(gui, &format!("{e:#}"), true),
    };
    let Ok(bucket) = accounts.find(id) else { return say(gui, "Storage account unavailable.", true) };
    {
        let mut form = gui.settings.form.borrow_mut();
        let (policy, threshold, days) = accounts.storage_policy(bucket);
        let shown = Bucket { sharing: Some(policy.clone()), threshold_mb: threshold, days, ..bucket.clone() };
        fields(&mut form, &shown);
        form.extra("storage.policy_legacy").starts_on(bucket.sharing.is_none() && !policy.all_accounts);
        form.baseline_on("storage.policy_managed", bucket.sharing.is_some());
        let mut items = vec![("*".into(), "All Accounts".into())];
        items.extend(cfg.mail_accounts().map(|a| (thurn_app::config::account_id(&a.name).to_string(), a.label().to_owned())));
        let chosen = if policy.all_accounts { vec!["*".into()] } else { policy.accounts };
        // Replace the initial picker with the account inventory, preserving its baseline.
        form.set_picks("storage.accounts", items, &chosen);
    }
    let users: Vec<_> = cfg.accounts.iter().filter_map(|mail| {
        let rule = accounts.rule(&mail.name);
        (rule.storage == id).then(|| area::StorageUser {
            account: mail.name.as_str().into(),
            label: cfg.account_label(&mail.name).into(),
            detail: policy(&rule).into(),
        })
    }).collect();
    global(gui, |a| {
        a.set_storage_access(if bucket.read_only { "Read only" } else { "Read and write configured" }.into());
        a.set_storage_unused(match (users.is_empty(), bucket.read_only) {
            (false, _) => "",
            (_, true) => "Available for retrieving previously shared files.",
            _ => "No mail account uses this storage by default.",
        }.into());
        a.set_storage_users(list(users));
    });
    account_hint(&mut gui.settings.form.borrow_mut());
    gui.settings.accounts.page.borrow_mut().storage = Some(bucket.clone());
    super::private_sync::refresh(gui);
}

fn policy(rule: &Rule) -> String {
    let policy = match rule.mode {
        Mode::Disabled => "Disabled".into(),
        Mode::Automatic => format!("Automatic · {} MB", rule.threshold_mb),
        Mode::Ask => format!("Ask · {} MB", rule.threshold_mb),
        Mode::Manual => "Manual only".into(),
    };
    if !rule.enabled() { return policy; }
    format!("{policy} · {} {}", rule.days, if rule.days == 1 { "day" } else { "days" })
}

fn affected(gui: &Gui, accounts: &Accounts, id: &str) -> String {
    let Some(cfg) = config(gui) else { return "Mail accounts using this storage".into() };
    cfg.accounts.iter().filter(|a| accounts.rule(&a.name).storage == id).map(|a| cfg.account_label(&a.name)).collect::<Vec<_>>().join(", ")
}

pub fn save(gui: &Gui) {
    let Some(id) = gui.settings.accounts.page.borrow().storage.as_ref().map(|s| s.id.clone()) else { return };
    let new = values(&gui.settings.form.borrow(), &id);
    let accounts = match Accounts::load(&gui.paths) {
        Ok(a) => a,
        Err(e) => return say(gui, &format!("{e:#}"), true),
    };
    let Ok(old) = accounts.find(&id) else { return say(gui, "Reload the storage account.", true) };
    let moved = old.target() != new.target();
    let users = affected(gui, &accounts, &id);
    if !moved && (!new.read_only || old.read_only || users.is_empty()) { return run(gui, false); }
    let mut detail = if moved {
        format!("Files and links stay at {}. Keep the old location as a separate read-only account to retrieve its files.", old.target())
    } else {
        "Existing links stay active until they expire.".to_owned()
    };
    if !users.is_empty() {
        let effect = if new.sharing.is_some() {
            if new.read_only { "Sharing through this service is paused while it is read only." }
            else { "The selected accounts will share new files to the new location." }
        } else { "This clears the previous sharing settings. Configure sharing on the Shared Files tab to resume." };
        detail.push_str(&format!("\n\nAccounts affected: {users}. {effect}"));
    }
    // The save that waits for this answer has not failed.
    let next = gui.settings.after.take();
    let g = gui.weak();
    gui.confirm_in(frame(gui).as_ref(), if moved { "Change storage location?" } else { "Make storage read only?" }, &detail, "Save", move || {
        let Some(g) = g.upgrade() else { return };
        g.settings.after.replace(next);
        run(&g, false);
    });
}

pub fn run(gui: &Gui, test: bool) {
    let (Some(id), Some(w)) = (gui.settings.accounts.page.borrow().storage.as_ref().map(|s| s.id.clone()), window(gui)) else { return };
    let (bucket, secret) = { let form = gui.settings.form.borrow(); (values(&form, &id), form.text("storage.secret").to_owned()) };
    w.set_busy(true);
    say(gui, if test { "Testing the storage connection…" } else { "Saving storage settings…" }, false);
    let (g, paths) = (gui.rc(), gui.paths.clone());
    thurn_app::runtime::spawn(async move {
        let result = thurn_app::jobs::work("storage", move || submit(&paths, bucket, &secret, test)).await
            .unwrap_or_else(|e| Err(anyhow::anyhow!(e)));
        w.set_busy(g.engine.applying.get());
        match result {
            Ok(_) if test => say(&g, TESTED, false),
            Ok(id) => {
                fill_list(&g, Some(&format!("{PREFIX}{id}")));
                say(&g, "Storage settings saved.", false);
                finish_save(&g);
            }
            Err(e) => {
                g.settings.after.take();
                say(&g, &format!("{e:#}"), true);
            }
        }
    });
}

pub fn remove(gui: &Gui, id: &str) {
    if thurn_app::private_sync::selection(&gui.store).ok().flatten().is_some_and(|s| s.storage == id) {
        return say(gui, "Turn off private sync in Sync & Backup before removing this account.", true);
    }
    let Ok(accounts) = Accounts::load(&gui.paths) else { return };
    let Ok(bucket) = accounts.find(id) else { return };
    let users = affected(gui, &accounts, id);
    let mut detail = "This removes the saved credential. Remote files and existing links stay in place.".to_owned();
    if !users.is_empty() { detail.push_str(&format!("\n\nSharing will be disabled for {users}.")); }
    let (g, id) = (gui.rc(), id.to_owned());
    gui.confirm_in(frame(gui).as_ref(), &format!("Remove {}?", bucket.name), &detail, "Remove", move || {
        thurn_app::runtime::spawn(async move {
            let paths = g.paths.clone();
            let result = thurn_app::jobs::work("storage", move || Accounts::remove(&paths, &id)).await;
            fill_list(&g, Some(""));
            match result {
                Ok(Ok(())) => say(&g, "Storage account removed.", false),
                Ok(Err(e)) => say(&g, &format!("{e:#}"), true),
                Err(_) => say(&g, "Could not remove account", true),
            }
        });
    });
}

pub fn stored_files(gui: &std::rc::Rc<Gui>) {
    let (Some(frame), Some(key)) = (frame(gui), key(gui)) else { return };
    if let Some(id) = key.strip_prefix(PREFIX) { gui.stored_files(Some(&frame), id); }
}

pub fn focus_sharing(gui: &Gui) {
    super::super::set_tab(gui, "Shared Files");
    if let Some(w) = window(gui) { form::focus(&w.global::<area::Form>(), "storage.accounts"); }
}

/// Open service-wide sharing controls from a composer.
pub fn file_sharing(gui: &Gui, mail: &str) {
    let accounts = Accounts::load(&gui.paths).unwrap_or_default();
    let preferred = accounts.rule(mail).storage;
    let id = accounts.find(&preferred).ok().or_else(|| accounts.storage.first()).map(|s| s.id.clone());
    super::super::show(gui, "");
    leave(gui, move |g| {
        if let Some(id) = id {
            fill_list(g, Some(&format!("{PREFIX}{id}")));
            focus_sharing(g);
        } else { setup::open(g, setup::Type::Storage, None); }
    });
}

pub fn add(gui: &Gui) {
    super::super::show(gui, "");
    leave(gui, |g| setup::open(g, setup::Type::Storage, None));
}

fn account_hint(form: &mut Form) {
    let chosen = form.chosen("storage.accounts");
    let hint = if chosen.iter().any(|s| s == "*") { "All Accounts".into() }
        else if chosen.is_empty() { "No accounts selected".into() }
        else if chosen.len() == 1 { "1 account selected".into() }
        else { format!("{} accounts selected", chosen.len()) };
    form.set_hint("storage.accounts", &hint);
}
