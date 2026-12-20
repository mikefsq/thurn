use super::*;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Preset {
    Microsoft,
    Google,
    Fastmail,
    ICloud,
}

impl Preset {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "microsoft" | "office365" | "o365" | "outlook" => Preset::Microsoft,
            "google" | "gmail" => Preset::Google,
            "fastmail" => Preset::Fastmail,
            "icloud" | "apple" => Preset::ICloud,
            _ => bail!("unknown provider {s:?}: microsoft, google, fastmail or icloud"),
        })
    }
}

pub const APPLE_ACCOUNT: &str = "https://account.apple.com/";

/// Google account page for creating an app password for mail access.
pub const GOOGLE_APP_PASSWORDS: &str = "https://myaccount.google.com/apppasswords";

#[derive(Clone, Copy, Debug)]
pub struct PresetServices {
    pub contacts: bool,
    pub calendars: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Spec {
    /// First-run opt-in, committed with the new mail account.
    pub enable_clamd: bool,
    /// User-visible account label. Creation generates the storage key separately.
    pub name: String,
    pub email: String,
    /// Sender name for the first identity (the CLI --display-name option).
    pub display_name: Option<String>,
    /// JMAP discovery base; mutually exclusive with IMAP.
    pub jmap_url: Option<String>,
    pub api_token: bool,
    pub jmap_contacts: bool,
    pub jmap_calendars: bool,
    pub mail_disabled: bool,
    pub tasks_enabled: Option<bool>,
    pub contacts_disabled: bool,
    pub calendars_disabled: bool,
    pub carddav_url: Option<String>,
    pub caldav_url: Option<String>,
    pub calendar_mail_accounts: Vec<String>,
    pub imap_host: String,
    pub imap_port: Option<u16>,
    pub imap_security: Option<Security>,
    pub smtp_host: String,
    pub graph_send: bool,
    pub graph_receive: bool,
    pub preset_services: Option<PresetServices>,
    pub microsoft_tenant: Option<String>,
    pub smtp_port: Option<u16>,
    pub smtp_security: Option<Security>,
    pub user: Option<String>,
    pub smtp_user: Option<String>,
    pub dav_user: Option<String>,
    /// Shell command that supplies the account password at sign-in.
    pub password_cmd: Option<String>,
    pub password: Option<String>,
    pub oauth: Option<(crate::config::Provider, Option<String>)>,
    /// Client secret associated with a custom OAuth registration.
    pub client_secret: Option<String>,
}

/// Setup accepts a single mailbox, without display names or address lists.
pub fn valid_mailbox(address: &str) -> bool {
    address.parse::<lettre::Address>().is_ok()
}

impl Spec {
    /// Fill server settings from a preset (explicit values win).
    pub fn apply_preset(&mut self, p: Preset, client_id: Option<String>) -> Result<()> {
        let (imap, smtp, smtp_sec, provider) = match p {
            Preset::ICloud => ("imap.mail.me.com", "smtp.mail.me.com", Security::Starttls, None),
            Preset::Microsoft => ("outlook.office365.com", "smtp.office365.com", Security::Starttls, Some(crate::config::Provider::Microsoft)),
            Preset::Google => ("imap.gmail.com", "smtp.gmail.com", Security::Tls, Some(crate::config::Provider::Google)),
            Preset::Fastmail => ("imap.fastmail.com", "smtp.fastmail.com", Security::Tls, Some(crate::config::Provider::Fastmail)),
        };
        if p == Preset::Fastmail && self.jmap_url.is_some() && !self.api_token && (self.password.is_some() || self.password_cmd.is_some()) {
            bail!("choose API token or Fastmail OAuth for JMAP");
        }
        if self.jmap_url.is_some() && p != Preset::Fastmail {
            bail!("this provider preset uses IMAP");
        }
        if p == Preset::ICloud {
            anyhow::ensure!(!self.api_token && self.oauth.is_none() && client_id.is_none() && self.client_secret.is_none()
                && !self.graph_receive && !self.graph_send && !self.jmap_contacts && !self.jmap_calendars,
                "iCloud requires an Apple app-specific password and uses IMAP, SMTP, CardDAV and CalDAV.");
            if let Some(password) = &mut self.password { crate::imap::normalize_icloud_password(password)?; }
            anyhow::ensure!(self.password_cmd.as_ref().is_none_or(|c| !c.trim().is_empty()), "Enter an Apple app-specific password.");
            // Apple normally uses the local part for IMAP, the full address for
            // SMTP, and the Apple Account login (which can differ) for DAV.
            if self.user.is_none() && let Some((user, domain)) = self.email.rsplit_once('@')
                && matches!(domain.to_ascii_lowercase().as_str(), "icloud.com" | "me.com" | "mac.com") {
                self.user = Some(user.into());
            }
            self.smtp_user.get_or_insert_with(|| self.email.clone());
            self.dav_user.get_or_insert_with(|| self.email.clone());
            let services = self.preset_services.take().unwrap_or(PresetServices {
                contacts: self.carddav_url.is_some() && !self.contacts_disabled,
                calendars: self.caldav_url.is_some() && !self.calendars_disabled,
            });
            anyhow::ensure!(!self.mail_disabled || services.contacts || services.calendars || self.tasks_enabled == Some(true), "Choose Mail, Contacts, Calendars or Tasks.");
            if self.carddav_url.is_none() { self.carddav_url = thurn_dav::preset("icloud.com", thurn_dav::Kind::Contacts); }
            if self.caldav_url.is_none() { self.caldav_url = thurn_dav::preset("icloud.com", thurn_dav::Kind::Calendars); }
            self.contacts_disabled = !services.contacts;
            self.calendars_disabled = !services.calendars;
            if self.calendars_disabled { self.calendar_mail_accounts.clear(); }
        }
        if !self.graph_receive && self.jmap_url.is_none() && self.imap_host.is_empty() {
            self.imap_host = imap.into();
        }
        if self.jmap_url.is_none() && self.smtp_host.is_empty() {
            self.smtp_host = smtp.into();
            self.smtp_security.get_or_insert(smtp_sec);
        }
        if p == Preset::Fastmail && (self.jmap_url.is_some() || self.password.is_none() && self.password_cmd.is_none()) {
            self.jmap_contacts = self.carddav_url.is_none();
            if !self.jmap_calendars && !self.api_token && self.caldav_url.is_none() {
                self.caldav_url = thurn_dav::preset("fastmail.com", thurn_dav::Kind::Calendars);
            }
        }
        if let Some(provider) = provider
            && !self.api_token
            && self.password_cmd.is_none()
            && self.password.is_none()
        {
            if client_id.as_deref().is_none_or(|id| id.trim().is_empty()) {
                crate::oauth::require_registration(provider)?;
            }
            self.oauth = Some((provider, client_id));
        }
        Ok(())
    }

    /// Apply the Fastmail form's service choices after setting the mail protocol and credential.
    pub fn set_fastmail_services(&mut self, native_contacts: bool, contacts_on: bool, calendars_on: bool) -> Result<()> {
        self.carddav_url = thurn_dav::preset("fastmail.com", thurn_dav::Kind::Contacts);
        self.caldav_url = thurn_dav::preset("fastmail.com", thurn_dav::Kind::Calendars);
        self.set_jmap_services(native_contacts, contacts_on && (!self.api_token || native_contacts), calendars_on && (!self.api_token || self.jmap_calendars))
    }

    pub fn set_jmap_services(&mut self, native_contacts: bool, contacts_on: bool, calendars_on: bool) -> Result<()> {
        anyhow::ensure!(!contacts_on || native_contacts || self.carddav_url.is_some(), "Enter the CardDAV server URL or disable contacts.");
        anyhow::ensure!(!calendars_on || self.jmap_calendars || self.caldav_url.is_some(), "Enter the CalDAV server URL or disable calendars.");
        self.jmap_contacts = native_contacts;
        if native_contacts { self.carddav_url = None; }
        if self.jmap_calendars { self.caldav_url = None; }
        self.contacts_disabled = !contacts_on;
        self.calendars_disabled = !calendars_on;
        if self.calendars_disabled { self.calendar_mail_accounts.clear(); }
        Ok(())
    }

    pub(super) fn to_toml(&self) -> Result<String> {
        anyhow::ensure!(!self.jmap_calendars || self.caldav_url.is_none(), "Choose JMAP calendars or a CalDAV URL");
        if self.name.is_empty() || (!self.graph_receive && self.jmap_url.is_none() && self.imap_host.is_empty()) {
            bail!("account needs a name and an IMAP host");
        }
        if !valid_mailbox(&self.email) {
            bail!("{:?} is not an email address", self.email);
        }
        let q = |s: &str| toml_edit::Value::from(s).to_string();
        let sec = |s: Security| match s {
            Security::Tls => "tls",
            Security::Starttls => "starttls",
            Security::Plain => "plain",
        };
        let key = uuid::Uuid::new_v4().to_string();
        let mut t = format!("\n[[account]]\nid = \"{}\"\ndisplay_name = {}\n", key, q(self.name.trim()));
        if let Some(services) = self.preset_services {
            anyhow::ensure!(matches!(self.oauth, Some((crate::config::Provider::Microsoft | crate::config::Provider::Google, _))), "Sign in with the provider to use its contacts or calendars.");
            anyhow::ensure!(!self.mail_disabled || services.contacts || services.calendars || self.tasks_enabled == Some(true), "Choose Mail, Contacts, Calendars or Tasks.");
        }
        if let Some(on) = self.tasks_enabled { t += &format!("tasks_enabled = {on}\n"); }
        if self.mail_disabled { t += "mail_enabled = false\n"; }
        t += &format!("\n[[account.identity]]\naddress = {}\n", q(&self.email));
        if let Some(n) = &self.display_name {
            t += &format!("name = {}\n", q(n));
        }
        if let Some(base) = &self.jmap_url {
            anyhow::ensure!(self.imap_host.is_empty(), "choose one incoming protocol");
            crate::jmap::server_url(base)?;
            t += &format!("\n[account.jmap]\nurl = {}\nuser = {}\n", q(base), q(self.user.as_deref().unwrap_or(&self.email)));
        } else if !self.graph_receive {
            t += &format!("\n[account.imap]\nhost = {}\nuser = {}\n", q(&self.imap_host), q(self.user.as_deref().unwrap_or(&self.email)));
            if let Some(p) = self.imap_port {
                t += &format!("port = {p}\n");
            }
            if let Some(s) = self.imap_security {
                t += &format!("security = \"{}\"\n", sec(s));
            }
        }
        if !self.smtp_host.is_empty() {
            t += &format!("\n[account.smtp]\nhost = {}\n", q(&self.smtp_host));
            if let Some(user) = &self.smtp_user { t += &format!("user = {}\n", q(user)); }
            if let Some(p) = self.smtp_port {
                t += &format!("port = {p}\n");
            }
            if let Some(s) = self.smtp_security {
                t += &format!("security = \"{}\"\n", sec(s));
            }
        }
        if self.graph_send || self.graph_receive {
            t += &format!("\n[account.graph]\nsend = {}\nreceive = {}\n", self.graph_send, self.graph_receive);
        }
        for (section, url) in [("dav", &self.carddav_url), ("cal", &self.caldav_url)] {
            if let Some(url) = url {
                thurn_dav::server_url(url)?;
                t += &format!("\n[account.{section}]\nurl = {}\n", q(url));
                if let Some(user) = &self.dav_user { t += &format!("user = {}\n", q(user)); }
            } else if section == "dav" && self.jmap_contacts {
                t += "\n[account.dav]\njmap = true\n";
            } else if section == "cal" && self.jmap_calendars {
                t += "\n[account.cal]\njmap = true\n";
            } else if section == "cal" && !self.calendar_mail_accounts.is_empty() {
                t += "\n[account.cal]\n";
            } else if self.preset_services.is_some_and(|s| if section == "dav" { s.contacts } else { s.calendars }) {
                t += &format!("\n[account.{section}]\nenabled = true\n");
            }
            if (section == "dav" && self.contacts_disabled && (url.is_some() || self.jmap_contacts))
                || (section == "cal" && self.calendars_disabled && (url.is_some() || self.jmap_calendars)) {
                t += "enabled = false\n";
            }
            if section == "cal" && !self.calendar_mail_accounts.is_empty() {
                let accounts: toml_edit::Array = self.calendar_mail_accounts.iter()
                    .map(|n| if n == &self.name { key.as_str() } else { n.as_str() }).collect();
                t += &format!("mail_accounts = {accounts}\n");
            }
        }
        t += "\n[account.auth]\n";
        if self.api_token {
            anyhow::ensure!(self.jmap_url.is_some() && self.oauth.is_none(), "API tokens require JMAP");
            anyhow::ensure!(self.smtp_host.is_empty(), "use JMAP submission with a JMAP API token");
            t += "method = \"token\"\n";
            if let Some(cmd) = &self.password_cmd {
                t += &format!("token_cmd = {}\n", q(cmd));
            } else {
                self.password.as_deref().filter(|s| !s.is_empty()).context("enter an API token")?;
            }
            return Ok(t);
        }
        match (&self.oauth, &self.password_cmd, &self.password) {
            (Some((provider, id)), _, _) => {
                let p = match provider {
                    crate::config::Provider::Microsoft => "microsoft",
                    crate::config::Provider::Fastmail => "fastmail",
                    crate::config::Provider::Google => "google",
                };
                t += &format!("method = \"oauth2\"\nprovider = \"{p}\"\n");
                if *provider == crate::config::Provider::Microsoft && let Some(tenant) = &self.microsoft_tenant {
                    t += &format!("tenant = {}\n", q(tenant));
                }
                if let Some(id) = id {
                    t += &format!("client_id = {}\n", q(id));
                    if self.client_secret.is_some() {
                        t += "client_secret_stored = true\n";
                    }
                }
            }
            (None, Some(cmd), _) => t += &format!("method = \"password\"\npassword_cmd = {}\n", q(cmd)),
            (None, None, Some(_)) => t += "method = \"password\"\n",
            (None, None, None) => bail!("account needs --password-cmd, --password, or OAuth (--provider + --client-id)"),
        }
        Ok(t)
    }
}
