//! General page: preferences that belong to no account.
use super::{Gui, area, form::{Edits, Kind}, reload_config, rules, say, saved, show_account, signatures, window};
use slint::ComponentHandle;
use thurn_app::{accounts::{self, AccountSettings, Value}, config::Config};
use thurn_pim::calendar::{Calendar, CollectionKind, visible_calendars};

const UNDO_SECONDS: [u64; 6] = [0, 5, 10, 20, 30, 60];
const TABS: [&str; 7] = [
    "Appearance & Reading", "Writing",
    if cfg!(any(target_os = "linux", target_os = "macos")) { "Notifications & Background" } else { "Notifications" },
    "Calendar", "Privacy & Security", "Signatures", "Rules",
];
/// Platform text size in points, from the 13 px of theme.slint.
const DEFAULT_POINTS: i32 = 10;

pub fn connect(gui: &Gui, window: &area::SettingsWindow) {
    let general = window.global::<area::General>();
    general.set_original(cfg!(feature = "blitz"));
    general.set_default_points(DEFAULT_POINTS);
    general.set_move_text(if thurn_auth::secrets::using_vault() { "Move to Vault" } else { "Move to the Keyring" }.into());
    let g = gui.weak();
    general.on_manage_vips(move || if let Some(g) = g.upgrade() && let Some(f) = super::frame(&g) { g.vip_senders(&f); });
    let g = gui.weak();
    general.on_move_passwords(move || if let Some(g) = g.upgrade() { move_passwords(&g); });
}

pub fn load(gui: &Gui, cfg: &Config) {
    let Some(w) = window(gui) else { return };
    let values = match AccountSettings::read(&gui.paths.config_file, "") {
        Ok(values) => values,
        Err(e) => return say(gui, &format!("Could not read settings: {e:#}"), true),
    };
    w.global::<area::Form>().set_tabs(super::list(TABS.map(Into::into)));
    let plain = cfg.plain_passwords();
    let general = w.global::<area::General>();
    general.set_plain(plain.join("\n").into());
    general.set_plain_text(slint::format!("{} credential{} written in config.toml", plain.len(), if plain.len() == 1 { " is" } else { "s are" }));
    general.set_moved(false);
    fill(gui, cfg, &values);
    signatures::load(gui, cfg);
    rules::load(gui, cfg);
}

fn fill(gui: &Gui, cfg: &Config, values: &AccountSettings) {
    let mut form = gui.settings.form.borrow_mut();
    let state = gui.state.borrow();
    form.extra("appearance.icons").at(state.icon_set as i32);
    form.extra("appearance.points").at(state.interface_points.unwrap_or(DEFAULT_POINTS));
    #[cfg(target_os = "macos")]
    form.extra("appearance.hide_menu_bar").starts_on(state.hide_menu_bar);

    let modes: &[&str] = if cfg!(feature = "blitz") { &["clean", "original", "text"] } else { &["clean", "text"] };
    form.field(values, "view.default", Kind::Choice(modes)).labels(modes.iter().copied());
    form.field(values, "view.reading_width", Kind::Choice(&["standard", "narrow", "wide", "full"]));
    form.field(values, "view.mark_read_seconds", Kind::Spin).at(cfg.view.mark_read_seconds.into());
    for key in ["view.list_scroll_lines", "view.message_scroll_lines"] { form.field(values, key, Kind::Number); }

    const FORMATS: &[&str] = &["plain", "rich"];
    form.field(values, "compose.format", Kind::Choice(FORMATS)).labels(FORMATS.iter().copied());
    form.field(values, "compose.reply_format", Kind::Choice(&["original", "plain", "rich"]));
    form.field(values, "compose.spell", Kind::Text);
    let delay = cfg.compose.undo_delay().as_secs();
    form.extra("compose.undo_send_seconds").at(UNDO_SECONDS.iter().position(|n| *n == delay).unwrap_or(2) as i32);

    form.extra("view.notify").at(if !cfg.view.notify { 2 } else { cfg.view.vip_only.into() });

    const DAYS: &[&str] = &["monday", "sunday"];
    form.field(values, "calendar.week_start", Kind::Choice(DAYS)).labels(DAYS.iter().copied());
    const TIMES: &[&str] = &["24h", "12h"];
    form.field(values, "calendar.time_format", Kind::Choice(TIMES)).labels(TIMES.iter().copied());
    for (key, label) in [("day_start", "Working day from"), ("day_end", "Working day until"), ("default_minutes", "New events last"),
        ("default_alert", "New event reminder"), ("notify_minutes", "Default alert"), ("sync_minutes", "Sync every")] {
        form.field(values, &format!("calendar.{key}"), Kind::Port(label));
    }
    let mut calendars = visible_calendars(&gui.store, cfg).unwrap_or_default();
    calendars.retain(Calendar::can_add);
    for (key, kind) in [("calendar.default_calendar", CollectionKind::Events), ("calendar.default_task_list", CollectionKind::Tasks)] {
        let field = form.field(values, key, Kind::Options);
        let (keys, labels) = destinations(gui, &calendars, kind, values.get(&key.split('.').collect::<Vec<_>>()));
        field.options(keys, labels);
    }

    form.field_or(values, "filters.virus", Kind::Choice(&["auto", "daemon", "console", "off"]), Some("off"));
    form.field(values, "filters.batch_messages", Kind::Int);
    form.field(values, "filters.spam", Kind::Toggle("auto"));
    const LEVELS: &[&str] = &["info", "debug", "trace", "warn", "error"];
    form.field(values, "logging.level", Kind::Choice(LEVELS)).labels(LEVELS.iter().copied());

    let checks: &[&str] = &["compose.reply_below_selection", "view.vip_verified", "view.private_notifications",
        "calendar.timezone_support", "calendar.private_reminders", "calendar.auto_apply", "filters.autoscan", "view.gpu_rendering"];
    for key in checks { form.field(values, key, Kind::Check); }
    let on: &[&str] = &["view.smooth_scrolling", "compose.user_agent", "calendar.reminders", "logging.redact", "security.warn_plain_passwords"];
    for key in on { form.field(values, key, Kind::CheckOn); }
    #[cfg(unix)]
    form.field(values, "view.unread_badge", Kind::CheckOn);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        form.field(values, "view.background", if cfg!(target_os = "macos") { Kind::CheckOn } else { Kind::Check });
        form.field(values, "view.tray_events", Kind::Check);
    }
    #[cfg(target_os = "macos")]
    form.field(values, "view.macos_menu_bar", Kind::Check);
    #[cfg(target_os = "linux")]
    for key in ["view.start_at_login", "view.start_hidden"] { form.field(values, key, Kind::Check); }
    drop(form);
    drop(state);
    limits(gui);
}

/// Keys and labels for a default collection. The label list starts with the unset choice.
fn destinations(gui: &Gui, calendars: &[Calendar], kind: CollectionKind, saved: Option<String>) -> (Vec<String>, Vec<String>) {
    let mut keys = vec![];
    let mut labels = vec!["Automatic".to_owned()];
    let cfg = gui.cfg();
    for c in calendars.iter().filter(|c| kind.writable(c)) {
        keys.push(c.preference_key());
        labels.push(format!("{} ({})", c.display_label(), cfg.account_label(&c.account)));
    }
    if let Some(key) = saved.filter(|key| !keys.contains(key)) {
        labels.push(if key.starts_with("id:") { "Unavailable — choose another".into() } else { format!("{key} (by name)") });
        keys.push(key);
    }
    (keys, labels)
}

/// Fields that work only together with another one.
fn limits(gui: &Gui) {
    let mut form = gui.settings.form.borrow_mut();
    let mode = form.index("view.notify");
    form.enable("view.vip_verified", mode == 1);
    form.enable("view.private_notifications", mode != 2);
    let virus = form.index("filters.virus");
    if virus >= 2 { form.set_on("filters.autoscan", false); }
    form.enable("filters.autoscan", virus < 2);
    form.enable("filters.batch_messages", virus != 3);
    #[cfg(target_os = "linux")]
    {
        let (background, login) = (form.on("view.background"), form.on("view.start_at_login"));
        form.enable("view.start_at_login", background);
        form.enable("view.start_hidden", background && login);
        form.enable("view.tray_events", background);
    }
}

pub fn edited(gui: &Gui, _key: &str) { limits(gui); }

fn edits(gui: &Gui) -> Result<Edits, String> {
    let form = gui.settings.form.borrow();
    let mut edits = form.edits()?;
    let mut set = |key: &str, value| edits.push((vec![key.split_once('.').unwrap().0.into(), key.split_once('.').unwrap().1.into()], value));
    if form.changed("view.notify") {
        let mode = form.index("view.notify");
        set("view.vip_only", Value::Bool(mode == 1));
        set("view.notify", Value::Bool(mode != 2));
    }
    if form.changed("compose.undo_send_seconds") {
        set("compose.undo_send_seconds", Value::Int(UNDO_SECONDS[form.index("compose.undo_send_seconds") as usize] as i64));
    }
    Ok(edits)
}

pub fn save(gui: &Gui) {
    if rules::dirty(gui) {
        rules::save(gui);
        if rules::dirty(gui) { return; }
    }
    let edits = match edits(gui) {
        Ok(edits) => edits,
        Err(e) => return say(gui, &e, true),
    };
    let signature = match signatures::save(gui) {
        Ok(saved) => saved,
        Err(e) => return say(gui, &format!("Not saved: {e:#}"), true),
    };
    if edits.is_empty() {
        if save_appearance(gui) || signature { saved(gui); } else { say(gui, "nothing changed", false); }
        let status = window(gui).map(|w| w.get_status());
        show_account(gui, "");
        if let Some(status) = status { say(gui, &status, false); }
        return super::finish_save(gui);
    }
    let refs: Vec<_> = edits.iter().map(|(path, value)| (path.iter().map(String::as_str).collect(), value.clone())).collect();
    match accounts::update_settings(&gui.paths, "", &refs, None, &[]) {
        Ok(cfg) => {
            save_appearance(gui);
            super::fill_list(gui, Some(""));
            say(gui, "Settings applied.", false);
            super::apply(gui, cfg, false);
            super::finish_save(gui);
        }
        Err(e) => say(gui, &format!("Not saved: {e:#}"), true),
    }
}

/// These live in gui-state, not in config.toml.
fn save_appearance(gui: &Gui) -> bool {
    let form = gui.settings.form.clone();
    let form = form.borrow();
    {
        let mut state = gui.state.borrow_mut();
        let points = form.index("appearance.points");
        let size = (points != DEFAULT_POINTS).then_some(points);
        let same = std::mem::replace(&mut state.interface_points, size) == size;
        let icons = match form.index("appearance.icons") {
            1 => thurn_app::ui_state::IconSet::Breeze,
            2 => thurn_app::ui_state::IconSet::Phosphor,
            3 => thurn_app::ui_state::IconSet::Lucide,
            4 => thurn_app::ui_state::IconSet::Tabler,
            5 => thurn_app::ui_state::IconSet::Fluent,
            6 => thurn_app::ui_state::IconSet::PhosphorDuotone,
            7 => thurn_app::ui_state::IconSet::FluentColor,

            _ => thurn_app::ui_state::IconSet::Adwaita,
        };
        let same = (std::mem::replace(&mut state.icon_set, icons) == icons) && same;
        #[cfg(target_os = "macos")]
        let same = {
            let hide = form.on("appearance.hide_menu_bar");
            std::mem::replace(&mut state.hide_menu_bar, hide) == hide && same
        };
        if same { return false; }
    }
    drop(form);
    gui.save_state();
    gui.apply_view();
    #[cfg(feature = "tasks")]
    crate::tasks::icons_changed(gui);
    true
}

fn move_passwords(gui: &Gui) {
    use thurn_auth::secrets;
    if !secrets::available() {
        return say(gui, if secrets::using_vault() { "Cannot read the credential vault." }
            else if cfg!(target_os = "macos") { "The login Keychain is unavailable." }
            else if cfg!(windows) { "Windows Credential Manager is unavailable." }
            else { "No keyring is running (GNOME Keyring, KeePassXC or KWallet with Secret Service)." }, true);
    }
    match accounts::move_passwords_to_keyring(&gui.paths.config_file) {
        Ok(moved) => {
            reload_config(gui);
            if let Some(w) = window(gui) { w.global::<area::General>().set_moved(true); }
            say(gui, &format!("Stored securely: {}", moved.join(", ")), false);
        }
        Err(e) => say(gui, &format!("{e:#}"), true),
    }
}
