//! Google sign-in: an app password for mail, OAuth for the ticked services, or both.
use super::{Kind, SECRET_HINT, Settings, Value, accounts};
use accounts::GoogleAccess;
use gtk::prelude::*;
use std::cell::Cell;
use std::rc::Rc;
use thurn_core::{
    config::{Account, Auth, Config, Provider},
    oauth,
};

type Edits = Vec<(Vec<String>, Value)>;

pub(super) struct GoogleForm {
    account: Account,
    mail_on: Option<gtk::CheckButton>,
    password: gtk::PasswordEntry,
    use_password: gtk::CheckButton,
    client_id: gtk::Entry,
    client_secret: gtk::Entry,
    original_id: String,
    saved_secret: bool,
    /// Config source for the app password. It takes precedence over secure storage.
    password_cmd: bool,
    saved_password: bool,
    /// Mail, Calendar, Contacts, Tasks.
    services: [gtk::CheckButton; 4],
    pub needs_sign_in: bool,
}

/// Whether anything signs in through this account's Google OAuth grant.
pub(super) fn oauth_in_use(cfg: &Config, acct: &Account) -> bool {
    let name = Some(acct.name.as_str());
    GoogleAccess::of(acct).oauth()
        || cfg.dav.iter().any(|d| d.enabled != Some(false) && d.oauth_account.as_deref() == name)
        || cfg.accounts.iter().flat_map(|a| [&a.dav, &a.cal]).flatten()
            .any(|d| d.enabled != Some(false) && d.oauth_account.as_deref() == name)
}

impl GoogleForm {
    pub fn attach(settings: &Rc<Settings>, grid: &gtk::Grid, cfg: &Config, acct: &Account, signed_in: bool) -> Self {
        let field = |path: &[&str]| settings.fields.borrow().iter().find(|f| f.path == path).map(|f| f.widget.clone());
        let mail_on = field(&["mail_enabled"]).and_downcast::<gtk::CheckButton>();
        let (original_id, saved_secret, password_cmd, saved_password) = {
            let values = &settings.data.borrow().values;
            let set = |key| values.get(&["auth", key]).filter(|v| !v.trim().is_empty());
            (set("client_id").unwrap_or_default(), values.has_client_secret(), set("password_cmd").is_some(), set("password").is_some())
        };
        settings.field(grid, 0, &acct.name, "App password", &["auth", "password"], Kind::Secret,
            if password_cmd { "(from a command)" } else { SECRET_HINT });
        let password = field(&["auth", "password"]).and_downcast::<gtk::PasswordEntry>().unwrap();
        let use_password = gtk::CheckButton::with_label("Use app password for mail");
        let create = gtk::LinkButton::with_label(accounts::GOOGLE_APP_PASSWORDS, "Create an app password");
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.append(&use_password);
        row.append(&create);
        grid.attach(&row, 1, 1, 1, 1);

        let built_in = oauth::default_client_id(Provider::Google).is_some();
        let entry = |row, label: &str, hint: &str| {
            let entry = gtk::Entry::builder().hexpand(true).placeholder_text(hint).build();
            grid.attach(&crate::adaptive::caption(label, &entry), 0, row, 1, 1);
            grid.attach(&entry, 1, row, 1, 1);
            entry
        };
        let client_id = entry(2, "OAuth client ID", if built_in { "Thurn’s registration" } else { "Required for OAuth in this build" });
        client_id.set_text(&original_id);
        let client_secret = entry(3, "OAuth client secret", if saved_secret { "(unchanged)" } else if built_in { "Only with your own client ID" } else { "Client secret" });
        client_secret.set_visibility(false);

        let services = ["Mail", "Calendar", "Contacts", "Tasks"].map(gtk::CheckButton::with_label);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        for check in &services { row.append(check); }
        grid.attach(&crate::adaptive::caption("Use OAuth for", &services[0]), 0, 4, 1, 1);
        grid.attach(&row, 1, 4, 1, 1);

        let access = GoogleAccess::of(acct);
        for (check, on) in services.iter().zip([access.mail, access.calendar, access.contacts, access.tasks]) { check.set_active(on); }
        use_password.set_active(access.app_password);
        password.set_sensitive(access.app_password);
        let entry = password.clone();
        use_password.connect_toggled(move |c| entry.set_sensitive(c.is_active()));
        let mail = &services[0];
        for (check, other) in [(&use_password, mail), (mail, &use_password)] {
            let other = other.downgrade();
            check.connect_toggled(move |c| if c.is_active() && let Some(other) = other.upgrade() { other.set_active(false); });
        }
        // Neither choice applies while mail is off. Restore it when mail is turned on again.
        let by_password = Rc::new(Cell::new(acct.mail_oauth().is_none()));
        let update = {
            let (use_password, mail) = (use_password.clone(), mail.clone());
            move |on: bool| {
                if on {
                    if by_password.get() { use_password.set_active(true); } else { mail.set_active(true); }
                } else {
                    if use_password.is_active() || mail.is_active() { by_password.set(use_password.is_active()); }
                    use_password.set_active(false);
                    mail.set_active(false);
                }
                let tip = (!on).then_some("Mail is off on the Account tab.");
                for check in [&use_password, &mail] {
                    check.set_sensitive(on);
                    check.set_tooltip_text(tip);
                }
            }
        };
        match &mail_on {
            Some(toggle) => {
                if !toggle.is_active() { update(false); }
                toggle.connect_toggled(move |c| update(c.is_active()));
            }
            None => update(false),
        }

        let in_use = oauth_in_use(cfg, acct) && acct.oauth_provider().is_some();
        let consent = signed_in && settings.gui.upgrade().is_some_and(|g| oauth::needs_consent(acct, &g.paths, cfg));
        let (state, action) = match (in_use, signed_in) {
            (false, false) => ("Tick a service and save to sign in.", "Sign In…"),
            (true, false) => ("Signed out. Sign in to use the ticked services.", "Sign In…"),
            _ if consent => ("Sign in again to allow access to the ticked services.", "Sign In Again…"),
            _ => ("Signed in.", "Sign In Again…"),
        };
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.append(&gtk::Label::builder().label(state).wrap(true).xalign(0.0).max_width_chars(40).build());
        let button = gtk::Button::builder().label(action).sensitive(in_use).valign(gtk::Align::Center).build();
        let (weak, name) = (Rc::downgrade(settings), acct.name.clone());
        button.connect_clicked(move |_| {
            let Some(s) = weak.upgrade() else { return };
            if let Some(cfg) = s.on_disk_config() && let Ok(acct) = cfg.account(&name) { s.sign_in(acct); }
        });
        row.append(&button);
        grid.attach(&row, 1, 5, 1, 1);
        grid.attach(&super::google_privacy_notice(), 1, 6, 1, 1);
        Self { account: acct.clone(), mail_on, password, use_password, client_id, client_secret, original_id, saved_secret, password_cmd, saved_password, services,
            needs_sign_in: in_use && (!signed_in || consent) }
    }

    /// Settings shown by this form rather than as unrepresented config keys.
    pub fn manages(path: &[String]) -> bool {
        let path: Vec<&str> = path.iter().map(String::as_str).collect();
        matches!(path[..], ["auth", "mail_password" | "client_id" | "client_secret" | "client_secret_stored" | "tenant"]
            | ["cal" | "dav", "enabled"] | ["tasks_enabled"])
    }

    fn access(&self) -> GoogleAccess {
        let [mail, calendar, contacts, tasks] = self.services.each_ref().map(|c| c.is_active());
        GoogleAccess { app_password: self.use_password.is_active(), mail, calendar, contacts, tasks }
    }

    pub fn append_edits(&self, edits: &mut Edits) -> anyhow::Result<()> {
        let access = self.access();
        let mail = self.mail_on.as_ref().is_some_and(|c| c.is_active());
        let [id, secret] = [&self.client_id, &self.client_secret].map(|e| e.text().trim().to_owned());
        let before = GoogleAccess::of(&self.account);
        let changed = id != self.original_id || !secret.is_empty();
        edits.extend(access.edits(&self.account, mail)?);
        if access.app_password {
            let entered = !self.password.text().is_empty();
            anyhow::ensure!(entered || before.app_password || self.password_cmd || self.saved_password
                || thurn_core::secrets::contains("password", &self.account.name), "Enter the app password for mail.");
            if entered && self.password_cmd {
                edits.push((vec!["auth".into(), "password_cmd".into()], Value::Remove));
            }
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
            edits.push((vec!["auth".into(), "client_id".into()], if id.is_empty() { Value::Remove } else { Value::Str(id) }));
        }
        if !secret.is_empty() {
            edits.push((vec!["auth".into(), "client_secret".into()], Value::Str(secret)));
        }
        Ok(())
    }

    pub fn registration_changed(&self) -> bool {
        self.client_id.text().trim() != self.original_id || !self.client_secret.text().trim().is_empty()
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires isolated GTK and an empty temporary THURN_HOME"]
fn google_sign_in_form() -> anyhow::Result<()> {
    use std::io::Write;
    use thurn_core::secrets;
    let (_app, gui, ..) = crate::live::tests::test_mailboxes()?;
    let path = gui.paths.config_file.clone();
    write!(std::fs::OpenOptions::new().append(true).open(&path)?, r#"
[[account]]
name="google"
[[account.identity]]
address="me@example.org"
[account.imap]
host="imap.gmail.com"
user="me@example.org"
[account.smtp]
host="smtp.gmail.com"
[account.auth]
method="password"
"#)?;
    secrets::open_vault(&gui.paths, secrets::MasterPassword::new("test vault only".into()), true)?;
    Settings::open(&gui);
    let s = gui.windows.settings.borrow().clone().unwrap();
    s.fill_list(Some("google"));
    // Saving rebuilds the page, so look widgets up each time.
    macro_rules! form { ($field:ident) => { s.data.borrow().google.as_ref().unwrap().$field.clone() } }
    let services = || [0, 1, 2, 3].map(|i: usize| s.data.borrow().google.as_ref().unwrap().services[i].clone());
    let ticked = || services().map(|c| c.is_active());
    let mail_on = || form!(mail_on).unwrap();
    let account = || s.on_disk_config().unwrap().account("google").unwrap().clone();
    let config = || std::fs::read_to_string(&path).unwrap();
    let save = || {
        s.save();
        crate::live::tests::wait(|| s.window.get_sensitive() && !gui.engine.applying.get());
    };
    let before = config();

    // An existing app-password account.
    assert!(form!(use_password).is_active() && form!(password).is_sensitive());
    assert_eq!(ticked(), [false; 4]);
    assert!(crate::compose::find_button(s.window.upcast_ref(), "Change authentication…").is_none());
    assert!(!crate::compose::find_button(s.window.upcast_ref(), "Sign In…").unwrap().is_sensitive());
    form!(use_password).set_active(false);
    assert!(form!(password).get_visible() && !form!(password).is_sensitive());
    save();
    assert!(s.status.text().contains("Choose an app password or OAuth for mail"), "{}", s.status.text());
    form!(use_password).set_active(true);
    save();
    assert_eq!(config(), before);

    // App password for mail, OAuth for the calendar and tasks.
    form!(password).set_text("app-password");
    services()[1].set_active(true);
    services()[3].set_active(true);
    form!(client_id).set_text("client");
    save();
    assert!(s.status.text().contains("Enter the OAuth client secret"), "{}", s.status.text());
    form!(client_secret).set_text("client-secret");
    save();
    assert!(s.status.text().contains("Sign in on the Servers tab"), "{}", s.status.text());
    let acct = account();
    assert_eq!(GoogleAccess::of(&acct), GoogleAccess { app_password: true, calendar: true, tasks: true, ..Default::default() });
    assert!(acct.oauth_provider().is_some() && acct.mail_oauth().is_none());
    assert_eq!(secrets::get("password", "google").as_deref(), Some("app-password"));
    assert!(!config().contains("app-password") && !config().contains("client-secret"));
    assert_eq!(ticked(), [false, true, false, true]);
    assert_eq!(form!(client_id).text(), "client");
    assert!(form!(client_secret).text().is_empty() && !s.dirty());
    assert!(crate::compose::find_button(s.window.upcast_ref(), "Sign In…").unwrap().is_sensitive());
    s.fields.borrow().iter().for_each(|f| assert!(!GoogleForm::manages(&f.path), "{:?}", f.path));
    #[cfg(feature = "dev-shots")]
    if let Some(dir) = std::env::var_os("THURN_EVIDENCE_DIR") {
        s.tab.replace(Some("Servers".into()));
        s.restore_tab();
        s.window.set_default_size(900, 960);
        s.window.present();
        let start = std::time::Instant::now();
        crate::live::tests::wait(|| start.elapsed().as_millis() > 800);
        crate::compose::snapshot(&s.window, &std::path::Path::new(&dir).join("google-sign-in.png"));
    }

    // The two mail choices exclude each other. A disabled field never replaces the saved password.
    form!(password).set_text("ignored");
    services()[0].set_active(true);
    assert!(!form!(use_password).is_active() && !form!(password).is_sensitive());
    services()[1].set_active(false);
    save();
    assert_eq!(GoogleAccess::of(&account()), GoogleAccess { mail: true, tasks: true, ..Default::default() });
    assert_eq!(secrets::get("password", "google").as_deref(), Some("app-password"));

    // Turning mail off clears both choices and keeps the stored one.
    mail_on().set_active(false);
    assert!(!services()[0].is_sensitive() && !form!(use_password).is_sensitive());
    assert_eq!(ticked(), [false, false, false, true]);
    save();
    let acct = account();
    assert!(!acct.mail_enabled && acct.mail_oauth().is_some());
    mail_on().set_active(true);
    assert!(services()[0].is_active() && services()[0].is_sensitive());
    form!(use_password).set_active(true);
    save();
    assert_eq!(GoogleAccess::of(&account()), GoogleAccess { app_password: true, tasks: true, ..Default::default() });

    // Clearing the ID returns to the built-in registration, when this build has one.
    form!(client_id).set_text("");
    save();
    let cleared = matches!(account().auth, Auth::Oauth2 { client_id: None, client_secret_stored: false, .. });
    assert_eq!(cleared, oauth::default_client_id(Provider::Google).is_some(), "{}", s.status.text());
    s.window.close();
    gui.window.close();
    Ok(())
}
