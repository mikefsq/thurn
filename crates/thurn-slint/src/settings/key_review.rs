//! Fill in a signing key that the user picked in the Keys window. They save it themselves.
use super::{config, fill_list, form, leave, page, say, set_tab, show, window};
use crate::{Gui, ui::settings as area};
use slint::ComponentHandle;
use thurn_mail::crypto::{KeyInfo, Protocol};

pub fn review_key(gui: &Gui, account: &str, index: usize, address: &str, key: KeyInfo) {
    show(gui, "");
    let (account, address) = (account.to_owned(), address.to_owned());
    leave(gui, move |g| {
        let Some(cfg) = config(g) else { return say(g, "Reload settings and try again.", true) };
        if cfg.account(&account).ok().and_then(|a| a.identities.get(index)).is_none_or(|id| id.address != address) {
            return say(g, "The identity has changed. Select it again in Keys.", true);
        }
        fill_list(g, Some(&account));
        let Some(w) = window(g).filter(|_| page(g).as_deref() == Some(&account)) else { return };
        set_tab(g, "Identities");
        w.global::<area::Account>().set_open_identity(index as i32);
        let field = format!("identity.{index}.{}", if key.protocol == Protocol::Pgp { "pgp_key" } else { "smime_key" });
        let found = {
            let mut form = g.settings.form.borrow_mut();
            let found = form.get(&field).is_some() && form.text(&format!("identity.{index}.address")) == address;
            if found { form.set_text(&field, key.fingerprint.as_str()); }
            found
        };
        if !found { return say(g, "Could not find that identity. Check the account settings.", true); }
        let global = w.global::<area::Form>();
        form::refresh(&global);
        form::focus(&global, &field);
        super::changed(g);
        say(g, "Review the fingerprint and choose Save to assign it. Signing preferences are unchanged.", false);
    });
}
