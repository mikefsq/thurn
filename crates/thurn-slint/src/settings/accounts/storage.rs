//! S3 storage accounts, and which one each mail account shares files through.
use super::{Config, Form, area, config, fill_list, finish_save, form, frame, global, key, leave, list, say, setup, window};
use crate::Gui;
use slint::ComponentHandle;
use thurn_app::stored_files::{first_region, preset, provider_of, submit};
use thurn_mail::sharing::{Accounts, Mode, Rule, RuleChange, Settings as Bucket};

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
        ..Default::default()
    }
}

pub fn load(gui: &Gui, cfg: &Config, id: &str) {
    let accounts = match Accounts::load(&gui.paths) {
        Ok(a) => a,
        Err(e) => return say(gui, &format!("{e:#}"), true),
    };
    let Ok(bucket) = accounts.find(id) else { return say(gui, "Storage account unavailable.", true) };
    fields(&mut gui.settings.form.borrow_mut(), bucket);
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
    gui.settings.accounts.page.borrow_mut().storage = Some(bucket.clone());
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
        detail.push_str(&format!("\n\nThis clears the sharing settings for {users}. Select storage again for each account to resume sharing."));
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

/// Sharing rule of one mail account while its page is open.
pub struct RuleForm {
    original: Rule,
    /// ID and location per choice. The first is None.
    storage: Vec<(String, String)>,
}

pub fn load_rule(gui: &Gui, a: &area::Account<'_>, form: &mut Form, mail: &str) -> Option<RuleForm> {
    let accounts = Accounts::load(&gui.paths);
    a.set_sharing_error(accounts.as_ref().map_or_else(|e| slint::format!("{e:#}"), |_| "".into()));
    let accounts = accounts.unwrap_or_default();
    let writable: Vec<_> = accounts.storage.iter().filter(|s| !s.read_only).collect();
    a.set_has_storage(!writable.is_empty());
    if writable.is_empty() { return None; }
    let original = accounts.rule(mail);
    let at = writable.iter().position(|s| s.id == original.storage).map_or(0, |i| i as i32 + 1);
    form.extra("share.storage").at(at).labels(std::iter::once("None").chain(writable.iter().map(|s| s.name.as_str())));
    form.extra("share.mode").at(if at == 0 { 0 } else { original.mode as i32 });
    form.extra("share.threshold").at(original.threshold_mb as i32);
    form.extra("share.days").at(original.days as i32);
    form.extra("share.switch").starts_on(original.allow_switch);
    let storage = std::iter::once(Default::default()).chain(writable.iter().map(|s| (s.id.clone(), s.target()))).collect();
    Some(RuleForm { original, storage })
}

pub fn rule_edited(form: &mut Form, key: &str) {
    if key != "share.storage" { return; }
    match (form.index(key), form.index("share.mode")) {
        (0, _) => form.set_index("share.mode", Mode::Disabled as i32),
        (_, 0) => form.set_index("share.mode", Mode::Ask as i32),
        _ => {}
    }
}

impl RuleForm {
    fn chosen(&self, form: &Form) -> &(String, String) { &self.storage[form.index("share.storage") as usize] }

    pub fn change(&self, form: &Form) -> Option<RuleChange> {
        let (storage, target) = self.chosen(form).clone();
        let rule = Rule {
            storage,
            mode: [Mode::Disabled, Mode::Ask, Mode::Automatic, Mode::Manual][form.index("share.mode") as usize],
            threshold_mb: form.index("share.threshold") as u32,
            days: form.index("share.days") as u32,
            allow_switch: form.on("share.switch"),
        };
        (rule != self.original).then(|| RuleChange { previous: self.original.clone(), rule, target })
    }
}

pub fn edit_selected(gui: &Gui) {
    let id = gui.settings.accounts.page.borrow().sharing.as_ref().map(|rule| rule.chosen(&gui.settings.form.borrow()).0.clone());
    if let Some(id) = id { leave(gui, move |g| fill_list(g, Some(&format!("{PREFIX}{id}")))); }
}

/// Choose a new storage account for the open mail account. Save still has to write it.
pub fn select(gui: &Gui, id: &str) {
    let at = gui.settings.accounts.page.borrow().sharing.as_ref().and_then(|rule| rule.storage.iter().position(|(s, _)| s == id));
    let Some(at) = at else { return };
    {
        let mut form = gui.settings.form.borrow_mut();
        form.set_index("share.storage", at as i32);
        rule_edited(&mut form, "share.storage");
    }
    super::super::changed(gui);
    super::refresh(gui);
}

pub fn focus_sharing(gui: &Gui) {
    super::super::set_tab(gui, "Account");
    if let Some(w) = window(gui) { form::focus(&w.global::<area::Form>(), "share.storage"); }
}

/// File Sharing settings of a mail account.
pub fn file_sharing(gui: &Gui, mail: &str) {
    super::super::show(gui, "");
    if key(gui).as_deref() == Some(mail) { return focus_sharing(gui); }
    let mail = mail.to_owned();
    leave(gui, move |g| {
        fill_list(g, Some(&mail));
        focus_sharing(g);
    });
}

pub fn add(gui: &Gui) {
    super::super::show(gui, "");
    leave(gui, |g| setup::open(g, setup::Type::Storage, None));
}
