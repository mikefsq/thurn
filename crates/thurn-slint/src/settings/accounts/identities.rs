//! Addresses an account sends from.
use super::{Account, AccountSettings, Config, Form, Kind, accounts, area, frame, key, list, say, show_account, window};
use crate::Gui;
use slint::ComponentHandle;

pub fn load(gui: &Gui, a: &area::Account<'_>, form: &mut Form, cfg: &Config, acct: &Account, values: &AccountSettings) {
    let signatures = accounts::signature_names(cfg);
    let mut calendars = thurn_pim::calendar::visible_calendars(&gui.store, cfg).unwrap_or_default();
    calendars.retain(|c| c.can_add() && c.has_events());
    const ENCRYPT: &[&str] = &["never", "always", "when-possible"];
    for i in 0..acct.identities.len() {
        let key = |name: &str| format!("identity.{i}.{name}");
        for name in ["address", "name", "pgp_key", "smime_key"] { form.field(values, &key(name), Kind::Text); }
        form.field(values, &key("sign"), Kind::Check);
        form.field(values, &key("encrypt"), Kind::Choice(ENCRYPT));
        form.field(values, &key("crypto"), Kind::Choice(&["pgp", "smime"]));
        form.field(values, &key("use_signature"), Kind::Options)
            .options(signatures.clone(), std::iter::once("None").chain(signatures.iter().map(String::as_str)));

        let mut keys: Vec<_> = calendars.iter().map(|c| format!("{}/{}", c.account, c.name)).collect();
        let mut labels = vec!["Ask (the last one used)".to_owned()];
        labels.extend(calendars.iter().map(|c| format!("{} ({})", c.name, cfg.account_label(&c.account))));
        let index = i.to_string();
        let saved = values.get(&["identity", &index, "calendar"]);
        // Older settings hold the calendar name alone.
        let mut at = saved.as_ref().and_then(|s| keys.iter().position(|k| k == s).or_else(|| calendars.iter().position(|c| c.name == *s)));
        if let Some(s) = saved.filter(|_| at.is_none()) {
            at = Some(keys.len());
            labels.push(format!("{s} (not found)"));
            keys.push(s);
        }
        form.field(values, &key("calendar"), Kind::Options).options(keys, labels).at(at.map_or(0, |i| i as i32 + 1));
    }
    a.set_identities(list(acct.identities.iter().map(|id| area::IdentityHead {
        address: id.address.as_str().into(),
        name: id.name.as_deref().unwrap_or_default().into(),
        signature: id.use_signature.as_deref().filter(|n| signatures.iter().any(|s| s == n)).unwrap_or("no signature").into(),
    })));
    a.set_open_identity(if acct.identities.len() == 1 { 0 } else { -1 });
}

/// Settings of `account` after an edit of its identities.
fn reload(gui: &Gui, account: &str) {
    show_account(gui, account);
    super::super::saved(gui);
}

pub fn add(gui: &Gui) {
    if super::super::dirty(gui) { return say(gui, "Save or revert your changes before adding an identity.", true); }
    let (Some(account), Ok(dialog)) = (key(gui), area::IdentityWindow::new()) else { return };
    let opened = gui.open_modal(&dialog, frame(gui).as_ref());
    let g = gui.weak();
    let opened = std::rc::Rc::downgrade(&opened);
    dialog.on_add(move |address, name| {
        let (Some(g), Some(opened)) = (g.upgrade(), opened.upgrade()) else { return };
        match accounts::add_identity(&g.paths.config_file, &account, address.trim(), Some(name.trim())) {
            Ok(_) => { opened.close(); reload(&g, &account); }
            Err(e) => say(&g, &format!("{e:#}"), true),
        }
    });
}

pub fn remove(gui: &Gui) {
    let (Some(account), Some(w)) = (key(gui), window(gui)) else { return };
    let a = w.global::<area::Account>();
    let Ok(open) = usize::try_from(a.get_open_identity()) else { return say(gui, "open the identity to remove (click it)", false) };
    if slint::Model::row_count(&a.get_identities()) < 2 { return say(gui, "an account needs at least one identity", true); }
    if super::super::dirty(gui) { return say(gui, "Save or revert your changes before removing an identity.", true); }
    match accounts::remove_identity(&gui.paths.config_file, &account, open) {
        Ok(_) => reload(gui, &account),
        Err(e) => say(gui, &format!("{e:#}"), true),
    }
}
