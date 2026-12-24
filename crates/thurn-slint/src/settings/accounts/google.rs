//! Google sign-in: an app password for mail, OAuth for the ticked services, or both.
use super::{Account, AccountSettings, Auth, Config, Edits, Form, GoogleAccess, Kind, Provider, Value, area, oauth_in_use};
use crate::Gui;
use std::cell::Cell;
use thurn_app::oauth;

pub struct GoogleForm {
    account: Account,
    /// Mail choice to restore when mail is turned on again.
    by_password: Cell<bool>,
    original_id: String,
    saved_secret: bool,
    /// Config source for the app password. It takes precedence over secure storage.
    password_cmd: bool,
    saved_password: bool,
    pub needs_sign_in: bool,
}

/// Settings of this form that config.toml keeps under other names.
pub fn manages(path: &[&str]) -> bool {
    matches!(path, ["auth", "mail_password" | "client_id" | "client_secret" | "client_secret_stored" | "tenant"]
        | ["cal" | "dav", "enabled"] | ["tasks_enabled"])
}

impl GoogleForm {
    pub fn load(gui: &Gui, a: &area::Account<'_>, form: &mut Form, cfg: &Config, acct: &Account, values: &AccountSettings, signed_in: bool) -> Self {
        let set = |key| values.get(&["auth", key]).filter(|v| !v.trim().is_empty());
        let access = GoogleAccess::of(acct);
        let in_use = acct.enabled && oauth_in_use(cfg, acct) && acct.oauth_provider().is_some();
        let consent = signed_in && oauth::needs_consent(acct, &gui.paths, cfg);
        let g = Self {
            account: acct.clone(),
            by_password: Cell::new(acct.mail_oauth().is_none()),
            original_id: set("client_id").unwrap_or_default(),
            saved_secret: values.has_client_secret(),
            password_cmd: set("password_cmd").is_some(),
            saved_password: set("password").is_some(),
            needs_sign_in: in_use && (!signed_in || consent),
        };
        let built_in = oauth::default_client_id(Provider::Google).is_some();
        form.field(values, "auth.password", Kind::Secret);
        form.extra("google.use_password").starts_on(access.app_password);
        form.extra("auth.client_id").starts_as(g.original_id.as_str())
            .hint(if built_in { "Thurn’s registration" } else { "Required for OAuth in this build" });
        form.extra("auth.client_secret").hint(if g.saved_secret { "(unchanged)" } else if built_in { "Only with your own client ID" } else { "Client secret" });
        for (key, on) in [("mail", access.mail), ("calendar", access.calendar), ("contacts", access.contacts), ("tasks", access.tasks)] {
            form.extra(&format!("google.{key}")).starts_on(on);
        }
        g.limits(form);
        let (state, action) = match (in_use, signed_in) {
            (false, false) => ("Google OAuth: not in use. Select a service and save to enable sign-in.", "Sign In…"),
            (true, false) => ("Google OAuth: Signed out. Sign in to use the selected OAuth services.", "Sign In…"),
            _ if consent => ("Google OAuth: Sign in again to allow access to the selected services.", "Sign In Again…"),
            _ => ("Google OAuth: Signed in.", "Sign In Again…"),
        };
        a.set_google_state(state.into());
        a.set_google_action(action.into());
        a.set_google_ready(in_use);
        a.set_has_command(g.password_cmd);
        g
    }

    fn limits(&self, form: &mut Form) {
        let mail = form.on("mail_enabled");
        for key in ["google.use_password", "google.mail"] { form.enable(key, mail); }
        form.enable("auth.password", form.on("google.use_password"));
    }

    pub fn edited(&self, form: &mut Form, key: &str) {
        match key {
            "google.use_password" if form.on(key) => form.set_on("google.mail", false),
            "google.mail" if form.on(key) => form.set_on("google.use_password", false),
            "mail_enabled" if form.on(key) => form.set_on(if self.by_password.get() { "google.use_password" } else { "google.mail" }, true),
            "mail_enabled" => {
                let password = form.on("google.use_password");
                if password || form.on("google.mail") { self.by_password.set(password); }
                for key in ["google.use_password", "google.mail"] { form.set_on(key, false); }
            }
            _ => {}
        }
        self.limits(form);
    }

    pub fn registration_changed(&self, form: &Form) -> bool {
        form.text("auth.client_id").trim() != self.original_id || !form.text("auth.client_secret").trim().is_empty()
    }

    pub fn edits(&self, form: &Form, edits: &mut Edits) -> anyhow::Result<()> {
        // Saving account availability or appearance must not require credentials.
        // Keep incomplete registrations editable on builds without bundled OAuth.
        if !["mail_enabled", "google.use_password", "google.mail", "google.calendar", "google.contacts", "google.tasks",
            "auth.client_id", "auth.client_secret", "auth.password"].iter().any(|key| form.changed(key)) {
            return Ok(());
        }
        let on = |key| form.on(key);
        let access = GoogleAccess {
            app_password: on("google.use_password"), mail: on("google.mail"),
            calendar: on("google.calendar"), contacts: on("google.contacts"), tasks: on("google.tasks"),
        };
        let path = |key: &str| vec!["auth".to_owned(), key.to_owned()];
        let [id, secret] = ["auth.client_id", "auth.client_secret"].map(|k| form.text(k).trim().to_owned());
        let changed = self.registration_changed(form);
        edits.extend(access.edits(&self.account, on("mail_enabled"))?);
        if access.app_password {
            let entered = !form.text("auth.password").is_empty();
            anyhow::ensure!(entered || GoogleAccess::of(&self.account).app_password || self.password_cmd || self.saved_password
                || thurn_auth::secrets::contains("password", &self.account.name), "Enter the app password for mail.");
            if entered && self.password_cmd { edits.push((path("password_cmd"), Value::Remove)); }
        }
        if !access.oauth() && matches!(self.account.auth, Auth::Password { .. }) {
            anyhow::ensure!(!changed, "Tick a service to use OAuth for, or clear the OAuth client ID and secret.");
            return Ok(());
        }
        if access.oauth() && id.is_empty() {
            anyhow::ensure!(oauth::default_client_id(Provider::Google).is_some(),
                "This build has no Google OAuth registration. Enter an OAuth client ID and secret.");
        }
        if changed {
            anyhow::ensure!(!id.is_empty() || secret.is_empty(), "Enter the OAuth client ID for this secret.");
            anyhow::ensure!(id.is_empty() || !secret.is_empty() || self.saved_secret && id == self.original_id,
                "Enter the OAuth client secret for this client ID.");
        }
        if id != self.original_id {
            edits.push((path("client_id"), if id.is_empty() { Value::Remove } else { Value::Str(id) }));
        }
        if !secret.is_empty() { edits.push((path("client_secret"), Value::Str(secret))); }
        Ok(())
    }
}
