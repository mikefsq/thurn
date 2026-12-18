//! Account configuration, connection tests, local data removal, and encrypted import and
//! export. Configuration edits preserve comments.

pub mod credentials;

use crate::Paths;
use crate::oauth::store_key::{self, Key, Entry, Inventory};
use crate::platform::filesystem::{stage, replace_private as write_private};
use crate::config::{Account, Config, Security};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Preset {
    Microsoft,
    Google,
    Fastmail,
}

impl Preset {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "microsoft" | "office365" | "o365" | "outlook" => Preset::Microsoft,
            "google" | "gmail" => Preset::Google,
            "fastmail" => Preset::Fastmail,
            _ => bail!("unknown provider {s:?}: microsoft, google or fastmail"),
        })
    }
}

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
    /// Shell command that supplies the account password at sign-in.
    pub password_cmd: Option<String>,
    pub password: Option<String>,
    pub oauth: Option<(crate::config::Provider, Option<String>)>,
    /// Client secret associated with a custom OAuth registration.
    pub client_secret: Option<String>,
}

impl Spec {
    /// Fill server settings from a preset (explicit values win).
    pub fn apply_preset(&mut self, p: Preset, client_id: Option<String>) -> Result<()> {
        let (imap, smtp, smtp_sec, provider) = match p {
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

    fn to_toml(&self) -> Result<String> {
        anyhow::ensure!(!self.jmap_calendars || self.caldav_url.is_none(), "Choose JMAP calendars or a CalDAV URL");
        if self.name.is_empty() || (!self.graph_receive && self.jmap_url.is_none() && self.imap_host.is_empty()) {
            bail!("account needs a name and an IMAP host");
        }
        if !self.email.contains('@') {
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
            anyhow::ensure!(!self.mail_disabled || services.contacts || services.calendars, "Choose Mail, Contacts, or Calendars.");
        }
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

fn read_config_text(path: &Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(initial_config()),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn validate_text(text: &str) -> Result<Config> {
    let cfg: Config = toml::from_str(text).context("the resulting config would be invalid")?;
    // Recovery, removal and offline maintenance must work on older profiles.
    Config::validate_structure(&cfg)?;
    Ok(cfg)
}

fn validate_edit(path: &Path, text: &str) -> Result<Config> {
    let cfg = validate_text(text)?;
    if cfg.validate_transports(None).is_err() {
        let previous = validate_text(&read_config_text(path)?)?;
        cfg.validate_transports(Some(&previous))?;
    }
    Ok(cfg)
}

/// Only config edits follow leaf symlinks. Never follow links for private stores.
pub(crate) fn config_target(path: &Path) -> Result<std::path::PathBuf> {
    match path.symlink_metadata() {
        Ok(m) if m.is_symlink() => path.canonicalize().context("Cannot resolve configuration link"),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(path.to_owned()),
    }
}

/// Lock a stable sidecar, since each save replaces the configuration inode.
pub(crate) struct ConfigEdit {
    pub(crate) path: std::path::PathBuf,
    _lock: std::fs::File,
}

impl ConfigEdit {
    pub(crate) fn lock(path: &Path) -> Result<Self> {
        use crate::platform::permissions;
        let target = config_target(path)?;
        if target != path {
            let meta = permissions::open_regular(&target)?.metadata()?;
            anyhow::ensure!(!meta.permissions().readonly(), "Linked configuration is read-only");
        }
        permissions::private_dir().recursive(true).create(target.parent().context("Missing configuration directory")?)?;
        let mut sidecar = target.as_os_str().to_owned();
        sidecar.push(".lock");
        let lock = permissions::signal_file(Path::new(&sidecar))?;
        lock.lock()?;
        Ok(Self { path: target, _lock: lock })
    }

    // Include services borrowing this sign-in, but never change another
    // provider's settings or a service using its own explicit password.
    pub(crate) fn disable_denied(&self, owner: &str, contacts: bool, calendar: bool) -> Result<()> {
        let mut doc = self.document()?;
        for section in ["account", "dav"] {
            let Some(entries) = doc.get_mut(section).and_then(|a| a.as_array_of_tables_mut()) else { continue };
            for entry in entries.iter_mut() {
                let linked = |d: &dyn toml_edit::TableLike| d.get("oauth_account").and_then(|v| v.as_str()) == Some(owner);
                if section == "dav" {
                    if linked(entry) && (if entry["kind"].as_str() == Some("carddav") { contacts } else { calendar }) {
                        entry["enabled"] = toml_edit::value(false);
                    }
                    continue;
                }
                let own = account_key(entry) == Some(owner);
                for (name, denied) in [("dav", contacts), ("cal", calendar)] {
                    if denied && let Some(d) = entry.get_mut(name).and_then(|v| v.as_table_like_mut())
                        && (linked(d) || own && !["oauth_account", "password", "password_cmd"].iter().any(|k| d.contains_key(k))) {
                        d.insert("enabled", toml_edit::value(false));
                    }
                }
            }
        }
        self.save(&doc.to_string())?;
        Ok(())
    }

    fn document(&self) -> Result<toml_edit::DocumentMut> {
        read_config_text(&self.path)?.parse().context("the current config doesn't parse; fix it first")
    }

    fn open(path: &Path) -> Result<(Self, toml_edit::DocumentMut)> {
        let file = Self::lock(path)?;
        let doc = file.document()?;
        Ok((file, doc))
    }

    fn save(&self, text: &str) -> Result<Config> {
        let cfg = validate_edit(&self.path, text)?;
        self.write(text)?;
        Ok(cfg)
    }

    pub(crate) fn write(&self, text: &str) -> Result<()> {
        write_private(&self.path, text.as_bytes())?;
        Ok(())
    }

    // Both recovery journals require a durable config before advancing, even
    // if a previous attempt already replaced the file before a crash.
    pub(crate) fn publish_removal(&self, paths: &Paths, original: &str, updated: &str) -> Result<()> {
        let held = if original != updated { Some(store_key::lock(paths)?) } else { None };
        anyhow::ensure!(std::fs::read_to_string(&self.path)? == original, "Settings changed during account removal");
        if let Some(held) = held {
            Inventory::profile(paths, store_key::owners(&validate_text(original)?))?.preserve(&held)?;
            self.write(updated)?;
        }
        crate::platform::filesystem::sync_dir(self.path.parent().context("Missing configuration directory")?)?;
        Ok(())
    }
}

/// Edit a private working copy and validate it before replacing the active file.
pub fn edit_config(path: &Path, edit: impl FnOnce(&Path) -> Result<()>) -> Result<bool> {
    let original = read_config_text(path)?;
    let draft = stage(path, original.as_bytes())?;
    edit(draft.path())?;
    let edited = std::fs::read_to_string(draft.path())?;
    if edited == original {
        return Ok(false);
    }
    let file = ConfigEdit::lock(path)?;
    anyhow::ensure!(read_config_text(&file.path)? == original, "configuration changed while editing; reopen the editor");
    file.save(&edited)?;
    Ok(true)
}

#[cfg(test)]
fn check_and_write(path: &Path, text: &str) -> Result<Config> {
    ConfigEdit::lock(path)?.save(text)
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    List(Vec<String>),
    Remove,
}

pub(crate) fn account_key(table: &toml_edit::Table) -> Option<&str> {
    table.get("id").or_else(|| table.get("name"))?.as_str()
}

/// An empty account name selects top-level preferences.
pub(crate) fn find_account<'a>(doc: &'a mut toml_edit::DocumentMut, name: &str) -> Result<&'a mut toml_edit::Table> {
    if name.is_empty() {
        return Ok(doc.as_table_mut());
    }
    let list = ["account", "dav", "local"]
        .into_iter()
        .find(|k| doc.get(k).and_then(|a| a.as_array_of_tables()).is_some_and(|a| a.iter().any(|t| account_key(t) == Some(name))))
        .with_context(|| format!("no account named {name:?}"))?;
    doc.get_mut(list)
        .and_then(|a| a.as_array_of_tables_mut())
        .and_then(|a| a.iter_mut().find(|t| account_key(t) == Some(name)))
        .with_context(|| format!("no account named {name:?}"))
}

/// Standalone DAV services use a separate `[[dav]]` entry.
#[derive(Default, Clone, Debug)]
pub struct DavSpec {
    pub mail_accounts: Option<Vec<String>>,
    pub name: String,
    /// "carddav" or "caldav"
    pub kind: String,
    pub url: String,
    pub user: String,
    pub password: Option<String>,
    pub password_cmd: Option<String>,
    /// Use this (Google) mail account's sign-in.
    pub oauth_account: Option<String>,
}

pub fn add_local(paths: &Paths, name: &str, directory: &Path) -> Result<Config> {
    let path = directory.canonicalize().context("Open the Maildir folder")?;
    crate::store::local::validate_root(paths, &path)?;
    register_local(paths, name, &path, false)
}

/// Initialize a new or empty directory as a private Maildir and attach it.
pub fn create_local(paths: &Paths, name: &str, directory: &Path) -> Result<Config> {
    anyhow::ensure!(directory.is_absolute(), "Choose a folder or enter its full path");
    let path = if directory.try_exists()? {
        directory.canonicalize()?
    } else {
        let parent = directory.parent().context("Choose a folder for the archive")?;
        parent.canonicalize().context("Choose an existing parent folder")?
            .join(directory.file_name().context("Enter a name for the archive folder")?)
    };
    crate::store::local::validate_location(paths, &path)?;
    register_local(paths, name, &path, true)
}

fn register_local(paths: &Paths, name: &str, path: &Path, create: bool) -> Result<Config> {
    let store = crate::store::Store::open(paths)?;
    let (file, mut doc) = ConfigEdit::open(&paths.config_file)?;
    let mut table = toml_edit::Table::new();
    table["id"] = toml_edit::value(uuid::Uuid::new_v4().to_string());
    table["display_name"] = toml_edit::value(name.trim());
    table["path"] = toml_edit::value(path.to_str().context("Maildir path must be UTF-8")?);
    doc.entry("local").or_insert_with(|| toml_edit::Item::ArrayOfTables(Default::default()))
        .as_array_of_tables_mut().context("expected [[local]]")?.push(table);
    let cfg = validate_text(&doc.to_string())?;
    store.check_local_source(cfg.local.last().unwrap())?;
    let mut created = Vec::new();
    let result = (|| -> Result<()> {
        if create {
            let dir = crate::platform::permissions::private_dir();
            if path.try_exists()? {
                anyhow::ensure!(path.is_dir() && path.read_dir()?.next().is_none(), "Choose an empty folder or enter a new folder path");
            } else {
                dir.create(path).context("Create the archive folder")?;
                created.push(path.to_owned());
            }
            for sub in ["cur", "new", "tmp"] {
                let child = path.join(sub);
                dir.create(&child).with_context(|| format!("Create Maildir directory {sub}"))?;
                created.push(child);
            }
        }
        file.write(&doc.to_string())
    })();
    if let Err(error) = result {
        for dir in created.iter().rev() {
            // A delivery made during setup belongs to the user.
            let _ = std::fs::remove_dir(dir);
        }
        return Err(error);
    }
    Ok(cfg)
}

pub fn add_dav(config_file: &Path, spec: &DavSpec) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    let mut t = toml_edit::Table::new();
    t["id"] = toml_edit::value(uuid::Uuid::new_v4().to_string());
    t["display_name"] = toml_edit::value(spec.name.trim());
    t["kind"] = toml_edit::value(spec.kind.as_str());
    t["url"] = toml_edit::value(spec.url.trim());
    t["user"] = toml_edit::value(spec.user.trim());
    if let Some(c) = spec.password_cmd.as_deref().filter(|p| !p.is_empty()) {
        t["password_cmd"] = toml_edit::value(c);
    }
    if let Some(o) = spec.oauth_account.as_deref().filter(|p| !p.is_empty()) {
        t["oauth_account"] = toml_edit::value(o);
    }
    if let Some(names) = &spec.mail_accounts {
        let accounts: toml_edit::Array = names.iter().map(String::as_str).collect();
        t["mail_accounts"] = toml_edit::value(accounts);
    }
    match doc.entry("dav").or_insert_with(|| toml_edit::Item::ArrayOfTables(Default::default())) {
        toml_edit::Item::ArrayOfTables(a) => a.push(t),
        _ => bail!("dav is not a list of [[dav]] sections"),
    }
    if let Some(pw) = spec.password.as_deref().filter(|p| !p.is_empty() && spec.password_cmd.as_deref().is_none_or(str::is_empty)) {
        let key = validate_edit(&file.path, &doc.to_string())?.dav.last().unwrap().name.clone();
        return publish_credential("password", &key, pw, || file.save(&doc.to_string()));
    }
    file.save(&doc.to_string())
}

/// Apply path-based edits and validate the resulting configuration before writing. Numeric
/// segments select entries such as identities.
pub fn update(config_file: &Path, account: &str, edits: &[(Vec<&str>, Value)]) -> Result<Config> {
    update_locked(&ConfigEdit::lock(config_file)?, account, edits)
}

fn update_locked(file: &ConfigEdit, account: &str, edits: &[(Vec<&str>, Value)]) -> Result<Config> {
    let mut doc = file.document()?;
    let acct = find_account(&mut doc, account)?;
    let had_secret = acct.get("auth").and_then(|auth| auth.get("client_secret_stored"))
        .and_then(|v| v.as_bool()) == Some(true);
    let mut secret = None;
    let mut reset_secret = false;
    for (path, value) in edits {
        if !account.is_empty() {
            anyhow::ensure!(!matches!(path.as_slice(), ["name"] | ["id"] | ["maildir_name"]), "Use the Maildir rename action to change storage");
            if path.as_slice() == ["display_name"] {
                anyhow::ensure!(matches!(value, Value::Str(v) if !v.trim().is_empty()), "Enter an account display name");
            }
        }
        let (last, parents) = path.split_last().context("empty setting path")?;
        // A numeric path segment selects an entry in a TOML array of tables.
        let mut table: &mut dyn toml_edit::TableLike = acct;
        let mut k = 0;
        while k < parents.len() {
            let seg = parents[k];
            let item = table.entry(seg).or_insert_with(|| {
                let mut t = toml_edit::Table::new();
                t.set_implicit(false);
                toml_edit::Item::Table(t)
            });
            table = match item {
                toml_edit::Item::Table(t) => {
                    k += 1;
                    t
                }
                toml_edit::Item::Value(toml_edit::Value::InlineTable(t)) => {
                    k += 1;
                    t
                }
                toml_edit::Item::ArrayOfTables(a) => {
                    let idx: usize = parents.get(k + 1).and_then(|n| n.parse().ok()).with_context(|| format!("{seg}: which one?"))?;
                    k += 2;
                    a.get_mut(idx).with_context(|| format!("no {seg} number {idx}"))?
                }
                _ => bail!("{seg} is not a section"),
            };
        }
        match path.as_slice() {
            ["auth", "client_secret_stored"] => bail!("The credential store manages this field."),
            ["auth", "client_secret"] => {
                secret = match value {
                    Value::Str(s) => Some(s.as_str()),
                    Value::Remove => None,
                    _ => bail!("Invalid OAuth client secret."),
                };
                reset_secret = true;
                continue;
            }
            ["auth"] if matches!(value, Value::Remove) => {
                secret = None;
                reset_secret = true;
            }
            ["auth", "client_id" | "provider"] => {
                let old = table.get(last).and_then(|v| v.as_str());
                reset_secret |= !matches!(value, Value::Str(v) if old == Some(v.as_str()));
            }
            _ => {}
        }
        let item = match value {
            Value::Remove => {
                table.remove(last);
                continue;
            }
            Value::Str(v) => toml_edit::value(v.as_str()),
            Value::Int(v) => toml_edit::value(*v),
            Value::Float(v) => toml_edit::value(*v),
            Value::Bool(v) => toml_edit::value(*v),
            Value::List(v) => {
                let mut arr = toml_edit::Array::new();
                for x in v {
                    arr.push(x.as_str());
                }
                toml_edit::value(arr)
            }
        };
        table.insert(last, item);
    }
    if reset_secret && let Some(auth) = acct.get_mut("auth").and_then(|a| a.as_table_like_mut()) {
        auth.remove("client_secret");
        auth.remove("client_secret_stored");
        if secret.is_some() {
            auth.insert("client_secret_stored", toml_edit::value(true));
        }
    }
    let text = doc.to_string();
    if let Some(secret) = secret {
        let cfg = validate_edit(&file.path, &text)?;
        return publish_client_secret(cfg.account(account)?, secret, || file.save(&text));
    }
    let cfg = file.save(&text)?;
    if reset_secret && had_secret && crate::secrets::delete("client_secret", account).is_err() {
        log::warn!("Could not remove the previous OAuth client secret. Unlock secure storage and run thurn-cli db clean.");
    }
    Ok(cfg)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Leaf {
    Str,
    Int,
    Float,
    Bool,
    List,
}

/// Read the editable values for a settings form once, including fields with implicit defaults.
#[derive(Default)]
pub struct AccountSettings(toml_edit::Table);

impl AccountSettings {
    pub fn read(config_file: &Path, account: &str) -> Result<Self> {
        let mut doc: toml_edit::DocumentMut = read_config_text(config_file)?.parse()?;
        Ok(Self(std::mem::take(find_account(&mut doc, account)?)))
    }

    /// Settings should never need to load a saved client secret into a widget.
    pub fn has_client_secret(&self) -> bool {
        self.0.get("auth").is_some_and(|auth| {
            auth.get("client_secret").and_then(|s| s.as_str()).is_some_and(|s| !s.is_empty())
                || auth.get("client_secret_stored").and_then(|v| v.as_bool()) == Some(true)
        })
    }

    /// Nested settings, excluding arrays of tables such as identities.
    pub fn leaves(&self) -> Vec<(Vec<String>, Leaf)> {
        fn walk(t: &dyn toml_edit::TableLike, at: &mut Vec<String>, out: &mut Vec<(Vec<String>, Leaf)>) {
            for (k, item) in t.iter() {
                at.push(k.to_string());
                match item {
                    toml_edit::Item::Table(t) => walk(t, at, out),
                    toml_edit::Item::Value(toml_edit::Value::InlineTable(t)) => walk(t, at, out),
                    toml_edit::Item::Value(v) => {
                        let leaf = match v {
                            toml_edit::Value::Integer(_) => Leaf::Int,
                            toml_edit::Value::Float(_) => Leaf::Float,
                            toml_edit::Value::Boolean(_) => Leaf::Bool,
                            toml_edit::Value::Array(_) => Leaf::List,
                            _ => Leaf::Str,
                        };
                        out.push((at.clone(), leaf));
                    }
                    _ => {}
                }
                at.pop();
            }
        }
        let mut out = vec![];
        walk(&self.0, &mut vec![], &mut out);
        out
    }

    /// Display a scalar without quotes and join list entries with commas.
    pub fn get(&self, path: &[&str]) -> Option<String> {
        let mut item: &toml_edit::Item = self.0.get(path.first()?)?;
        let mut k = 1;
        while k < path.len() {
            item = match item {
                toml_edit::Item::ArrayOfTables(a) => {
                    let t = a.get(path[k].parse().ok()?)?;
                    k += 1;
                    t.get(path.get(k)?)?
                }
                other => other.get(path[k])?,
            };
            k += 1;
        }
        Some(match item.as_value()? {
            toml_edit::Value::String(s) => s.value().clone(),
            toml_edit::Value::Array(a) => a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", "),
            v => v.to_string().trim().to_string(),
        })
    }
}

pub fn leaves(config_file: &Path, account: &str) -> Vec<(Vec<String>, Leaf)> {
    AccountSettings::read(config_file, account).map(|s| s.leaves()).unwrap_or_default()
}

pub fn get(config_file: &Path, account: &str, path: &[&str]) -> Option<String> {
    AccountSettings::read(config_file, account).ok()?.get(path)
}

pub fn add_identity(config_file: &Path, account: &str, address: &str, name: Option<&str>) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    let acct = find_account(&mut doc, account)?;
    let mut t = toml_edit::Table::new();
    t["address"] = toml_edit::value(address);
    if let Some(n) = name.filter(|n| !n.is_empty()) {
        t["name"] = toml_edit::value(n);
    }
    match acct.entry("identity").or_insert_with(|| toml_edit::Item::ArrayOfTables(Default::default())) {
        toml_edit::Item::ArrayOfTables(a) => a.push(t),
        _ => bail!("identity is not a list"),
    }
    file.save(&doc.to_string())
}

fn signatures_mut(doc: &mut toml_edit::DocumentMut) -> Result<&mut toml_edit::ArrayOfTables> {
    match doc.entry("signature").or_insert_with(|| toml_edit::Item::ArrayOfTables(Default::default())) {
        toml_edit::Item::ArrayOfTables(a) => Ok(a),
        _ => bail!("signature is not a list of [[signature]] sections"),
    }
}

/// Update signature references on all identities. Removing a signature clears those references.
fn rename_signature_refs(doc: &mut toml_edit::DocumentMut, from: &str, to: Option<&str>) {
    let Some(accts) = doc.get_mut("account").and_then(|a| a.as_array_of_tables_mut()) else { return };
    for a in accts.iter_mut() {
        let Some(ids) = a.get_mut("identity").and_then(|i| i.as_array_of_tables_mut()) else { continue };
        for id in ids.iter_mut() {
            if id.get("use_signature").and_then(|v| v.as_str()) == Some(from) {
                match to {
                    Some(n) => id["use_signature"] = toml_edit::value(n),
                    None => {
                        id.remove("use_signature");
                    }
                }
            }
        }
    }
}

/// Preserve configured signature order.
pub fn signature_names(cfg: &Config) -> Vec<String> {
    cfg.signatures.iter().map(|s| s.name.clone()).collect()
}

/// Choose an unused name for the new signature.
pub fn add_signature(config_file: &Path) -> Result<(Config, String)> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    let sigs = signatures_mut(&mut doc)?;
    let name = (1..).map(|n| if n == 1 { "Signature".to_string() } else { format!("Signature {n}") }).find(|n| !sigs.iter().any(|t| t.get("name").and_then(|v| v.as_str()) == Some(n.as_str()))).unwrap();
    let mut t = toml_edit::Table::new();
    t["name"] = toml_edit::value(name.as_str());
    t["text"] = toml_edit::value("");
    sigs.push(t);
    Ok((file.save(&doc.to_string())?, name))
}

/// Renaming a signature updates every identity that uses it. Absent HTML selects plain text.
pub fn set_signature(config_file: &Path, old_name: &str, name: &str, text: &str, html: Option<&str>) -> Result<Config> {
    let name = name.trim();
    if name.is_empty() {
        bail!("give the signature a name");
    }
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    let sigs = signatures_mut(&mut doc)?;
    if name != old_name && sigs.iter().any(|t| t.get("name").and_then(|v| v.as_str()) == Some(name)) {
        bail!("there is already a signature named {name:?}");
    }
    let t = sigs.iter_mut().find(|t| t.get("name").and_then(|v| v.as_str()) == Some(old_name)).with_context(|| format!("no signature named {old_name:?}"))?;
    t["name"] = toml_edit::value(name);
    t["text"] = toml_edit::value(text);
    match html {
        Some(h) => t["html"] = toml_edit::value(h),
        None => {
            t.remove("html");
        }
    }
    if name != old_name {
        rename_signature_refs(&mut doc, old_name, Some(name));
    }
    file.save(&doc.to_string())
}

/// Clear references from identities when deleting their signature.
pub fn remove_signature(config_file: &Path, name: &str) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    signatures_mut(&mut doc)?.retain(|t| t.get("name").and_then(|v| v.as_str()) != Some(name));
    if doc.get("signature").and_then(|a| a.as_array_of_tables()).is_some_and(|a| a.is_empty()) {
        doc.remove("signature");
    }
    rename_signature_refs(&mut doc, name, None);
    file.save(&doc.to_string())
}

/// Migrate inline identity signatures to named entries. Return whether the config changed.
pub fn migrate_signatures(config_file: &Path) -> Result<bool> {
    if !config_file.try_exists()? { return Ok(false) }
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    let mut taken: Vec<String> = doc
        .get("signature")
        .and_then(|a| a.as_array_of_tables())
        .map(|a| a.iter().filter_map(|t| t.get("name").and_then(|v| v.as_str()).map(str::to_string)).collect())
        .unwrap_or_default();
    let mut moved = vec![];
    let mut changed = false;
    if let Some(accts) = doc.get_mut("account").and_then(|a| a.as_array_of_tables_mut()) {
        for a in accts.iter_mut() {
            let Some(ids) = a.get_mut("identity").and_then(|i| i.as_array_of_tables_mut()) else { continue };
            for id in ids.iter_mut() {
                let text = id.get("signature").and_then(|v| v.as_str()).map(str::to_string);
                let html = id.get("signature_html").and_then(|v| v.as_str()).map(str::to_string);
                changed |= id.remove("signature").is_some();
                changed |= id.remove("signature_html").is_some();
                let Some(text) = text.filter(|t| !t.trim().is_empty()) else { continue };
                // Share one signature entry across identities with identical signatures.
                if let Some((n, _, _)) = moved.iter().find(|(_, t, h): &&(String, String, Option<String>)| *t == text && *h == html) {
                    id["use_signature"] = toml_edit::value(n.as_str());
                    continue;
                }
                let base = id.get("name").and_then(|v| v.as_str()).filter(|n| !n.is_empty()).or(id.get("address").and_then(|v| v.as_str())).unwrap_or("Signature").to_string();
                let name = (1..).map(|n| if n == 1 { base.clone() } else { format!("{base} {n}") }).find(|n| !taken.contains(n)).unwrap();
                taken.push(name.clone());
                id["use_signature"] = toml_edit::value(name.as_str());
                moved.push((name, text, html));
            }
        }
    }
    if moved.is_empty() {
        if changed {
            file.save(&doc.to_string())?;
        }
        return Ok(false);
    }
    let sigs = signatures_mut(&mut doc)?;
    for (name, text, html) in moved {
        let mut t = toml_edit::Table::new();
        t["name"] = toml_edit::value(name.as_str());
        t["text"] = toml_edit::value(text.as_str());
        if let Some(h) = html {
            t["html"] = toml_edit::value(h.as_str());
        }
        sigs.push(t);
    }
    file.save(&doc.to_string())?;
    Ok(true)
}

/// Replace a saved search with the same name, or append a new one.
pub fn add_search(config_file: &Path, name: &str, query: &str) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    let arr = doc.entry("search").or_insert_with(|| toml_edit::Item::ArrayOfTables(Default::default()));
    let toml_edit::Item::ArrayOfTables(a) = arr else { bail!("search is not a list of [[search]] sections") };
    a.retain(|t| t.get("name").and_then(|v| v.as_str()) != Some(name));
    let mut t = toml_edit::Table::new();
    t["name"] = toml_edit::value(name);
    t["query"] = toml_edit::value(query);
    a.push(t);
    file.save(&doc.to_string())
}

/// Only take disabled rules from the package, never general settings or accounts.
fn example_rules() -> Result<Vec<crate::config::Rule>> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Examples { rule: Vec<crate::config::Rule> }

    let exe = std::env::current_exe()?;
    let prefix = exe.parent().and_then(Path::parent).context("Missing installation directory")?;
    let path = ["Resources/share/thurn/rules.toml", "share/thurn/rules.toml", "share/thurn-cli/rules.toml"]
        .iter().map(|p| prefix.join(p)).find(|p| p.is_file())
        .or_else(|| {
            // Cargo places development and test binaries under target/.
            let root = prefix.ancestors().find(|p| p.ends_with("target")).and_then(Path::parent)?;
            Some(root.join("packaging/rules.toml")).filter(|p| p.is_file())
        });
    // CI can run the test suite with a target directory outside the checkout.
    #[cfg(test)]
    let path = path.or_else(|| Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/rules.toml")));
    let path = path.context("Example rules are not installed")?;
    let examples: Examples = toml::from_str(&std::fs::read_to_string(path)?)?;
    for r in &examples.rule {
        anyhow::ensure!(!r.enabled() && r.account.is_none() && !(r.trash && r.move_to.is_some())
            && !crate::search::parse(&r.when)?.is_empty(), "Invalid example rule");
    }
    Ok(examples.rule)
}

pub(crate) fn initial_config() -> String {
    let mut text = crate::config::EXAMPLE.to_string();
    if let Ok(rules) = example_rules() {
        let mut doc = toml_edit::DocumentMut::new();
        doc.insert("rule", toml_edit::Item::ArrayOfTables(rules.iter().map(rule_table).collect()));
        text.push('\n');
        text.push_str(&doc.to_string());
    }
    text
}

/// Append only missing examples on request. Preserve existing edits and rule order.
pub fn add_rule_examples(config_file: &Path) -> Result<Option<usize>> {
    let examples = example_rules()?;
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    let rules = doc.entry("rule").or_insert_with(|| toml_edit::Item::ArrayOfTables(Default::default()))
        .as_array_of_tables_mut().context("Expected [[rule]] sections")?;
    let first = rules.len();
    for rule in examples {
        if !rules.iter().any(|t| t.get("name").and_then(|n| n.as_str()).is_some_and(|n| n.eq_ignore_ascii_case(&rule.name))) {
            rules.push(rule_table(&rule));
        }
    }
    if first == rules.len() { return Ok(None); }
    file.save(&doc.to_string())?;
    Ok(Some(first))
}

fn rule_table(r: &crate::config::Rule) -> toml_edit::Table {
    let mut t = toml_edit::Table::new();
    t["name"] = toml_edit::value(r.name.trim());
    t["when"] = toml_edit::value(r.when.trim());
    if let Some(x) = r.account.as_ref().filter(|x| !x.is_empty()) {
        t["account"] = toml_edit::value(x.as_str());
    }
    if !r.enabled() {
        t["enabled"] = toml_edit::value(false);
    }
    if let Some(x) = r.move_to.as_ref().filter(|x| !x.trim().is_empty()) {
        t["move"] = toml_edit::value(x.trim());
    }
    if let Some(x) = r.tag.as_ref().filter(|x| !x.trim().is_empty()) {
        t["tag"] = toml_edit::value(x.trim());
    }
    for (k, on) in [("mark_read", r.mark_read), ("flag", r.flag), ("trash", r.trash), ("stop", r.stop)] {
        if on {
            t[k] = toml_edit::value(true);
        }
    }
    t
}

/// Preserve rule order because it controls evaluation.
pub fn set_rules(config_file: &Path, rules: &[crate::config::Rule]) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    if rules.is_empty() {
        doc.remove("rule");
    } else {
        doc.insert("rule", toml_edit::Item::ArrayOfTables(rules.iter().map(rule_table).collect()));
    }
    file.save(&doc.to_string())
}

/// Replace an existing feed with the same subscription name.
pub fn add_subscription(config_file: &Path, name: &str, url: &str, color: Option<&str>, refresh: Option<&str>) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    let arr = doc.entry("subscription").or_insert_with(|| toml_edit::Item::ArrayOfTables(Default::default()));
    let toml_edit::Item::ArrayOfTables(a) = arr else { bail!("subscription is not a list of [[subscription]] sections") };
    a.retain(|t| t.get("name").and_then(|v| v.as_str()) != Some(name));
    let mut t = toml_edit::Table::new();
    t["name"] = toml_edit::value(name);
    t["url"] = toml_edit::value(url);
    if let Some(c) = color.filter(|c| !c.is_empty()) {
        t["color"] = toml_edit::value(c);
    }
    if let Some(r) = refresh.filter(|r| !r.is_empty()) {
        t["refresh"] = toml_edit::value(r);
    }
    a.push(t);
    file.save(&doc.to_string())
}

/// Empty fields preserve the current name or color.
pub fn set_subscription(config_file: &Path, name: &str, new_name: &str, color: &str) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    let t = doc
        .get_mut("subscription")
        .and_then(|a| a.as_array_of_tables_mut())
        .and_then(|a| a.iter_mut().find(|t| t.get("name").and_then(|v| v.as_str()) == Some(name)))
        .with_context(|| format!("no subscription named {name:?}"))?;
    if !new_name.is_empty() {
        t["name"] = toml_edit::value(new_name);
    }
    if !color.is_empty() {
        t["color"] = toml_edit::value(color);
    }
    file.save(&doc.to_string())
}

pub fn remove_subscription(config_file: &Path, name: &str) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    if let Some(toml_edit::Item::ArrayOfTables(a)) = doc.get_mut("subscription") {
        a.retain(|t| t.get("name").and_then(|v| v.as_str()) != Some(name));
        if a.is_empty() {
            doc.remove("subscription");
        }
    }
    file.save(&doc.to_string())
}

pub fn remove_search(config_file: &Path, name: &str) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    if let Some(toml_edit::Item::ArrayOfTables(a)) = doc.get_mut("search") {
        a.retain(|t| t.get("name").and_then(|v| v.as_str()) != Some(name));
        if a.is_empty() {
            doc.remove("search");
        }
    }
    file.save(&doc.to_string())
}

pub fn remove_identity(config_file: &Path, account: &str, index: usize) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    let acct = find_account(&mut doc, account)?;
    match acct.get_mut("identity") {
        Some(toml_edit::Item::ArrayOfTables(a)) if a.len() > 1 && index < a.len() => {
            a.remove(index);
        }
        Some(toml_edit::Item::ArrayOfTables(_)) => bail!("an account needs at least one identity"),
        _ => bail!("no identities"),
    }
    file.save(&doc.to_string())
}

fn with_new_account(config_file: &Path, spec: &Spec) -> Result<String> {
    let text = read_config_text(config_file)?;
    let existing: Config = toml::from_str(&text).context("the current config doesn't parse; fix it first")?;
    if existing.account_key(spec.name.trim()).is_ok() {
        bail!("an account named {:?} already exists", spec.name);
    }
    let mut text = if spec.enable_clamd && existing.accounts.is_empty() && existing.dav.is_empty() && existing.local.is_empty() {
        let mut doc: toml_edit::DocumentMut = text.parse()?;
        let filters = doc.entry("filters").or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
            .as_table_like_mut().context("Invalid filters settings")?;
        filters.insert("virus", toml_edit::value("daemon"));
        filters.insert("autoscan", toml_edit::value(true));
        doc.to_string()
    } else { text };
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&spec.to_toml()?);
    Ok(text)
}


/// Verify the selected calendar protocol before fixing it in a new account.
/// Keep any new OAuth grant in memory until the user finishes adding the account.
pub fn check_new_jmap_calendar(paths: &Paths, spec: &Spec, cancellation: crate::oauth::Cancellation) -> Result<Option<crate::oauth::Token>> {
    let mut cfg = validate_edit(&paths.config_file, &with_new_account(&paths.config_file, spec)?)?;
    // The connection test needs the proposed credential only in memory.
    let acct = cfg.accounts.last_mut().context("Missing new account")?;
    match &mut acct.auth {
        crate::config::Auth::Password { password, password_cmd: None } => *password = spec.password.clone(),
        crate::config::Auth::Token { token, token_cmd: None } => *token = spec.password.clone(),
        crate::config::Auth::Oauth2 { client_secret, .. } => *client_secret = spec.client_secret.clone(),
        _ => {}
    }
    let acct = cfg.accounts.last().unwrap();
    if matches!(&acct.auth, crate::config::Auth::Oauth2 { .. }) {
        cancellation.check()?;
        let mut signin = crate::oauth::begin(acct, false, &cfg)?;
        cancellation.check()?;
        signin.cancellation = cancellation.clone();
        anyhow::ensure!(!signin.paste, "Calendar setup requires a loopback sign-in");
        crate::oauth::open_browser(&signin.url);
        let token = crate::oauth::exchange(acct, signin, None)?;
        cancellation.check()?;
        if token.calendar_granted() { crate::send::block_on(crate::jmap_calendar::test_bearer(acct, token.bearer()))?; }
        Ok(Some(token))
    } else {
        crate::send::block_on(crate::jmap_calendar::test(acct, paths))?;
        Ok(None)
    }
}

/// Preserve formatting outside the new account block.
pub fn add(config_file: &Path, spec: &Spec) -> Result<Config> {
    let file = ConfigEdit::lock(config_file)?;
    let text = with_new_account(&file.path, spec)?;
    if let Some(secret) = spec.client_secret.as_deref() {
        let cfg = validate_edit(&file.path, &text)?;
        return publish_client_secret(cfg.accounts.last().unwrap(), secret, || file.save(&text));
    }
    if let Some(pw) = spec.password.as_deref().filter(|_| spec.oauth.is_none() && spec.password_cmd.is_none()) {
        let key = validate_edit(&file.path, &text)?.accounts.last().unwrap().name.clone();
        return publish_credential("password", &key, pw, || file.save(&text));
    }
    file.save(&text)
}

/// Replace just the credentials. Keep the incoming server, sync state and Maildir.
pub fn change_mail_auth(path: &Path, name: &str, method: &str, credential: &str, client_secret: Option<&str>) -> Result<Config> {
    let mut edits = vec![(vec!["auth"], Value::Remove), (vec!["auth", "method"], Value::Str(method.into()))];
    let file = ConfigEdit::lock(path)?;
    let config = Config::load(&file.path)?;
    let account = config.account(name)?;
    match method {
        "oauth2" if account.google_server() => {
            edits.push((vec!["auth", "provider"], Value::Str("google".into())));
            if credential.is_empty() {
                crate::oauth::require_registration(crate::config::Provider::Google)?;
            } else {
                let secret = client_secret.filter(|v| !v.trim().is_empty()).context("Enter the Google client secret.")?;
                edits.push((vec!["auth", "client_id"], Value::Str(credential.into())));
                edits.push((vec!["auth", "client_secret"], Value::Str(secret.into())));
            }
            update_locked(&file, name, &edits)
        }
        "oauth2" if account.fastmail_server() => {
            edits.push((vec!["auth", "provider"], Value::Str("fastmail".into())));
            if !credential.is_empty() { edits.push((vec!["auth", "client_id"], Value::Str(credential.into()))); }
            update_locked(&file, name, &edits)
        }
        "token" | "password" => {
            anyhow::ensure!(method != "token" || account.is_jmap() && account.smtp.is_none(), "API tokens require JMAP submission");
            anyhow::ensure!(method != "password" || !account.is_jmap() || !account.fastmail_server(), "Fastmail JMAP requires a token or OAuth");
            anyhow::ensure!(!credential.trim().is_empty(), "enter the new credential");
            if account.google_server() {
                account.require_mail()?;
                let linked = config.dav.iter().any(|d| d.enabled != Some(false) && d.oauth_account.as_deref() == Some(name))
                    || config.accounts.iter().filter(|a| a.name != name).any(|a| {
                        [&a.dav, &a.cal].into_iter().flatten().any(|d| d.enabled != Some(false) && d.oauth_account.as_deref() == Some(name))
                    });
                anyhow::ensure!(!linked, "Another calendar or address book uses this Google sign-in. Change its sign-in first.");
                // Stop DAV workers in the same config update. Keep their settings and cached data.
                if account.dav.is_some() { edits.push((vec!["dav", "enabled"], Value::Bool(false))); }
                if account.cal.is_some() { edits.push((vec!["cal", "enabled"], Value::Bool(false))); }
            }
            publish_credential("password", &account.name, credential, || update_locked(&file, name, &edits))
        }
        _ => bail!("unsupported authentication method for this account"),
    }
}

fn publish_client_secret(acct: &Account, secret: &str, publish: impl FnOnce() -> Result<Config>) -> Result<Config> {
    let encoded = crate::oauth::encode_client_secret(acct, secret)?;
    publish_credential("client_secret", &acct.name, &encoded, publish)
}

fn publish_credential(kind: &str, key: &str, secret: &str, publish: impl FnOnce() -> Result<Config>) -> Result<Config> {
    use crate::secrets;
    let previous = secrets::lookup(kind, key)?;
    secrets::set(kind, key, secret)?;
    let result = (|| {
        anyhow::ensure!(secrets::lookup(kind, key)?.as_deref() == Some(secret), "Could not verify the saved credential");
        publish()
    })();
    if result.is_err() {
        match previous {
            Some(old) => secrets::set(kind, key, &old)?,
            None => secrets::delete(kind, key)?,
        }
    }
    result
}

// Configuration-only helper for TOML editing tests. Actual removal must also
// clear the index and saved sign-ins through remove_account.
#[cfg(test)]
fn remove(config_file: &Path, name: &str) -> Result<Config> {
    let file = ConfigEdit::lock(config_file)?;
    let cfg = Config::load_for_setup(&file.path)?;
    file.save(&without_account_text(&read_config_text(&file.path)?, cfg.account_key(name)?)?)
}

pub(crate) fn without_account_text(text: &str, name: &str) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = text.parse().context("the current config doesn't parse; fix it first")?;
    let list = ["account", "dav", "local"].into_iter().find(|key| doc.get(key).and_then(|a| a.as_array_of_tables())
        .is_some_and(|a| a.iter().any(|t| account_key(t) == Some(name))))
        .context("account not found")?;
    let accounts = doc.get_mut(list).and_then(|i| i.as_array_of_tables_mut()).context("no accounts in the config")?;
    let idx = accounts
        .iter()
        .position(|t| account_key(t) == Some(name))
        .with_context(|| format!("no account named {name:?}"))?;
    // Comments above a [[account]] header belong to that table in toml_edit;
    // keep them by handing them to the next block (or the end of the file).
    let lead = accounts
        .get(idx)
        .and_then(|t| t.decor().prefix())
        .and_then(|p| p.as_str())
        .unwrap_or("")
        .to_string();
    accounts.remove(idx);
    if let Some(next) = accounts.get_mut(idx) {
        let own = next.decor().prefix().and_then(|p| p.as_str()).unwrap_or("").to_string();
        next.decor_mut().set_prefix(format!("{lead}{own}"));
    } else {
        let trailing = doc.trailing().as_str().unwrap_or("").to_string();
        doc.set_trailing(format!("{lead}{trailing}"));
    }
    // Keep an emptied calendar mapping explicit so address matching cannot re-enable it.
    if list == "account"
        && let Some(dav) = doc.get_mut("dav").and_then(|i| i.as_array_of_tables_mut())
    {
        for t in dav.iter_mut() {
            if let Some(m) = t.get_mut("mail_accounts").and_then(|v| v.as_array_mut()) {
                m.retain(|v| v.as_str() != Some(name));
            }
        }
    }
    if list == "account" && let Some(accounts) = doc.get_mut("account").and_then(|i| i.as_array_of_tables_mut()) {
        for a in accounts.iter_mut() {
            if let Some(names) = a.get_mut("cal").and_then(|c| c.get_mut("mail_accounts")).and_then(|v| v.as_array_mut()) {
                names.retain(|v| v.as_str() != Some(name));
            }
        }
    }
    Ok(doc.to_string())
}

/// Test the account's configured connections and return one result per check.
pub async fn test(acct: &Account, paths: &Paths) -> Vec<(String, Result<()>)> {
    test_timed(acct, paths).await.into_iter().map(|(w, r, _)| (w, r)).collect()
}

/// Include elapsed milliseconds for each connection check.
pub async fn test_timed(acct: &Account, paths: &Paths) -> Vec<(String, Result<()>, u128)> {
    if !acct.mail_enabled { return vec![]; }
    let mut out = Vec::new();
    let t = std::time::Instant::now();
    let receive = async {
        if acct.receives_graph() {
            crate::graph_inbox::test(acct, paths).await
        } else if acct.is_jmap() {
            crate::jmap::connect(acct, paths).await.map(|_| ())
        } else {
            let mut c = crate::imap::connect(acct, paths).await?;
            let _ = c.session.logout().await;
            Ok(())
        }
    }
    .await;
    let label = match (&acct.imap, &acct.jmap) {
        (Some(i), _) => format!("IMAP {}:{}", i.host, i.port()),
        (_, Some(j)) => format!("JMAP {}", j.url),
        _ => acct.server(),
    };
    out.push((label, receive, t.elapsed().as_millis()));
    let t = std::time::Instant::now();
    if acct.sends_through_graph() {
        let result = crate::oauth::graph_send_token(acct, paths).await.map(|_| ());
        out.push(("sending via Microsoft Graph".into(), result, t.elapsed().as_millis()));
    } else if acct.is_jmap() && acct.smtp.is_none() {
        let result = crate::jmap::connect(acct, paths).await.and_then(|c| crate::jmap::require_capability(&c, "urn:ietf:params:jmap:submission"));
        out.push(("sending via JMAP submission".into(), result, t.elapsed().as_millis()));
    } else if let Some(smtp) = &acct.smtp {
        let r = async {
            let t = crate::send::transport(acct, paths).await?;
            anyhow::ensure!(t.test_connection().await?, "server did not accept the connection");
            Ok(())
        }
        .await;
        out.push((format!("SMTP {}:{}", smtp.host, smtp.port()), r, t.elapsed().as_millis()));
    } else {
        out.push(("SMTP".into(), Err(anyhow::anyhow!("not configured (receiving only)")), 0));
    }
    out
}

/// One connection check with its account, duration and diagnostic result.
pub struct Check {
    pub account: String,
    pub what: String,
    pub millis: u128,
    pub result: std::result::Result<String, String>,
}

/// Test configured services sequentially so progress can be reported per server.
pub async fn doctor(cfg: &Config, paths: &Paths) -> Vec<Check> {
    let mut out = vec![];
    for step in doctor_plan(cfg) {
        out.push(step.run(paths).await);
    }
    out
}

/// One check the Connection Doctor will make (listed before it runs).
pub struct Step {
    pub account: String,
    pub what: String,
    kind: StepKind,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum GraphCheck {
    Contacts,
    Calendars,
    Send,
}

enum StepKind {
    JmapContacts(Box<Account>),
    JmapCalendars(Box<Account>),
    Receive(Box<Account>),
    Send(Box<Account>),
    Dav(Box<Account>, crate::config::Dav, thurn_dav::Kind),
    /// Microsoft 365 through Graph: contacts, calendars, or permission to send
    Graph(Box<Account>, GraphCheck),
    /// Report this result without opening a connection.
    Known(std::result::Result<String, String>),
}

/// Test mail accounts first, then standalone DAV services.
pub fn doctor_plan(cfg: &Config) -> Vec<Step> {
    let mut out = vec![];
    let mut mail: Vec<&Account> = cfg.accounts.iter().collect();
    mail.sort_by_key(|a| a.name.to_lowercase());
    for acct in mail {
        if acct.mail_enabled {
            let receive = match (&acct.imap, &acct.jmap) {
                (Some(i), _) => format!("IMAP {}:{}", i.host, i.port()),
                (_, Some(j)) => format!("JMAP {}", j.url),
                _ => acct.server(),
            };
            out.push(Step { account: acct.name.clone(), what: receive, kind: StepKind::Receive(Box::new(acct.clone())) });
            let send = match &acct.smtp {
                _ if acct.sends_through_graph() => Step { account: acct.name.clone(), what: "Sending (Microsoft Graph) https://graph.microsoft.com".into(), kind: StepKind::Graph(Box::new(acct.clone()), GraphCheck::Send) },
                Some(smtp) => Step { account: acct.name.clone(), what: format!("SMTP {}:{}", smtp.host, smtp.port()), kind: StepKind::Send(Box::new(acct.clone())) },
                None if acct.is_jmap() => Step { account: acct.name.clone(), what: "sending via JMAP submission".into(), kind: StepKind::Send(Box::new(acct.clone())) },
                None => Step { account: acct.name.clone(), what: "SMTP".into(), kind: StepKind::Known(Ok("not set up (this account only receives)".into())) },
            };
            out.push(send);
        }
        dav_steps(acct, &mut out);
    }
    for d in cfg.dav.iter().filter(|d| d.enabled != Some(false)) {
        let kind = if d.kind == crate::config::DavKind::Caldav { thurn_dav::Kind::Calendars } else { thurn_dav::Kind::Contacts };
        out.push(match cfg.pim_account(&d.name) {
            Ok(acct) => match acct.dav.clone().or(acct.cal.clone()) {
                Some(c) => Step { account: d.name.clone(), what: dav_label(&c, kind), kind: StepKind::Dav(Box::new(acct), c, kind) },
                None => Step { account: d.name.clone(), what: "server".into(), kind: StepKind::Known(Err("no server set".into())) },
            },
            Err(e) => Step { account: d.name.clone(), what: "settings".into(), kind: StepKind::Known(Err(format!("{e:#}"))) },
        });
    }
    out
}

fn dav_steps(acct: &Account, out: &mut Vec<Step>) {
    for (dav, kind) in [(&acct.dav, thurn_dav::Kind::Contacts), (&acct.cal, thurn_dav::Kind::Calendars)] {
        if let Some(d) = dav.as_ref().filter(|d| d.enabled != Some(false)) {
            if kind == thurn_dav::Kind::Calendars && acct.jmap_calendars() {
                out.push(Step { account: acct.name.clone(), what: "Calendars (JMAP)".into(), kind: StepKind::JmapCalendars(Box::new(acct.clone())) });
                continue;
            }
            if kind == thurn_dav::Kind::Contacts && acct.jmap_contacts() {
                out.push(Step { account: acct.name.clone(), what: "Contacts (JMAP)".into(), kind: StepKind::JmapContacts(Box::new(acct.clone())) });
                continue;
            }
            if acct.is_microsoft() && d.url.is_none() {
                let (what, check) = if kind == thurn_dav::Kind::Calendars { ("Calendars", GraphCheck::Calendars) } else { ("Contacts", GraphCheck::Contacts) };
                out.push(Step { account: acct.name.clone(), what: format!("{what} (Microsoft Graph) https://graph.microsoft.com"), kind: StepKind::Graph(Box::new(acct.clone()), check) });
                continue;
            }
            out.push(Step { account: acct.name.clone(), what: dav_label(d, kind), kind: StepKind::Dav(Box::new(acct.clone()), d.clone(), kind) });
        }
    }
}

fn dav_label(d: &crate::config::Dav, kind: thurn_dav::Kind) -> String {
    format!("{} {}", if kind == thurn_dav::Kind::Calendars { "Calendars (CalDAV)" } else { "Contacts (CardDAV)" }, d.url.as_deref().unwrap_or("(found from the account)"))
}

impl Step {
    /// Verify authentication without modifying server data.
    pub async fn run(&self, paths: &Paths) -> Check {
        let t = std::time::Instant::now();
        let result: std::result::Result<String, String> = match &self.kind {
            StepKind::Known(r) => r.clone(),
            StepKind::JmapCalendars(acct) => crate::jmap_calendar::test(acct, paths).await
                .map(|n| format!("{n} calendars")).map_err(|e| format!("{e:#}")),
            StepKind::JmapContacts(acct) => crate::jmap_contacts::test(acct, paths).await
                .map(|n| format!("{n} address books")).map_err(|e| format!("{e:#}")),
            StepKind::Receive(acct) => async {
                if acct.receives_graph() {
                    crate::graph_inbox::test(acct, paths).await
                } else if acct.is_jmap() {
                    crate::jmap::connect(acct, paths).await.map(|_| ())
                } else {
                    let mut c = crate::imap::connect(acct, paths).await?;
                    let _ = c.session.logout().await;
                    Ok(())
                }
            }
            .await
            .map(|_| "connected".to_string())
            .map_err(|e| format!("{e:#}")),
            StepKind::Send(acct) if acct.is_jmap() && acct.smtp.is_none() => crate::jmap::connect(acct, paths).await
                .and_then(|c| crate::jmap::require_capability(&c, "urn:ietf:params:jmap:submission"))
                .map(|_| "JMAP submission available".to_owned()).map_err(|e| format!("{e:#}")),
            StepKind::Send(acct) => async {
                let t = crate::send::transport(acct, paths).await?;
                anyhow::ensure!(t.test_connection().await?, "server did not accept the connection");
                Ok(())
            }
            .await
            .map(|_| "connected".to_string())
            .map_err(|e: anyhow::Error| format!("{e:#}")),
            StepKind::Graph(acct, check) => async {
                if *check == GraphCheck::Send {
                    // Checking permission avoids sending a test message.
                    crate::oauth::graph_send_token(acct, paths).await?;
                    return Ok("allowed (nothing sent)".to_string());
                }
                let g = crate::graph_contacts::Graph::new(crate::oauth::graph_token(acct, paths).await?)?;
                let path = if *check == GraphCheck::Calendars { "me/calendars?$select=name" } else { "me/contactFolders?$select=displayName" };
                let (_, v) = g.call(crate::graph_contacts::Operation::Get, &format!("{}/{path}", crate::graph_contacts::base()), None, None).await?;
                let names: Vec<String> = v["value"].as_array().into_iter().flatten().filter_map(|x| x["name"].as_str().or(x["displayName"].as_str()).map(String::from)).collect();
                Ok::<_, anyhow::Error>(match check {
                    GraphCheck::Calendars => format!("{} found: {}", names.len(), names.join(", ")),
                    // Graph lists the default Contacts folder separately.
                    _ => format!("connected; {} more folders besides Contacts", names.len()),
                })
            }
            .await
            .map_err(|e| format!("{e:#}")),
            StepKind::Dav(acct, d, kind) => async {
                let c = crate::addressbook::client_for(acct, paths, d, *kind).await?;
                let cols = c.collections(*kind).await?;
                Ok::<_, anyhow::Error>(format!("{} found: {}", cols.len(), cols.iter().map(|c| c.name.clone()).collect::<Vec<_>>().join(", ")))
            }
            .await
            .map_err(|e| format!("{e:#}")),
        };
        Check { account: self.account.clone(), what: self.what.clone(), millis: t.elapsed().as_millis(), result }
    }
}


/// Preserve a calendar's legacy shared credential before replacing the contacts password.
pub fn store_password(config_file: &Path, name: &str, kind: &str, password: &str) -> Result<()> {
    if kind == "dav" && let Some((old, true)) = crate::secrets::lookup_entry("dav", name)? {
        let cfg = Config::load(config_file)?;
        let a = cfg.account(name)?;
        if a.cal.as_ref().is_some_and(|c| c.password.is_none() && c.password_cmd.is_none() && c.oauth_account.is_none())
            && crate::secrets::lookup("cal", name)?.is_none() {
            anyhow::ensure!(crate::addressbook::identical_dav_scopes(a)?, "Set the calendar password first. The two DAV services allow different origins.");
            crate::secrets::set("cal", name, &old)?;
            anyhow::ensure!(crate::secrets::lookup("cal", name)?.as_deref() == Some(&old), "Calendar password verification failed");
        }
    }
    crate::secrets::set(kind, name, password)
}

/// Move each credential to the keyring only after a successful readback. Return the migrated
/// entries.
pub fn move_passwords_to_keyring(config_file: &Path) -> Result<Vec<String>> {
    let file = ConfigEdit::lock(config_file)?;
    let cfg: Config = toml::from_str(&read_config_text(&file.path)?).context("the current config doesn't parse; fix it first")?;
    let mut moved = vec![];
    visit_passwords(&cfg, |name, kind, secret, path, what| {
        if kind == "client_secret" {
            update_locked(&file, name, &[(path.to_vec(), Value::Str(secret.into()))])?;
        } else {
            store_password(&file.path, name, kind, secret)?;
            anyhow::ensure!(crate::secrets::get(kind, name).as_deref() == Some(secret), "the keyring didn't keep {name}'s {what}");
            update_locked(&file, name, &[(path.to_vec(), Value::Remove)])?;
        }
        moved.push(format!("{name}: {what}"));
        Ok(())
    })?;
    Ok(moved)
}

fn visit_passwords(cfg: &Config, mut take: impl FnMut(&str, &str, &str, &[&str], &str) -> Result<()>) -> Result<()> {
    for a in &cfg.accounts {
        match &a.auth {
            crate::config::Auth::Password { password: Some(p), .. } => take(&a.name, "password", p, &["auth", "password"], "password")?,
            crate::config::Auth::Oauth2 { client_secret: Some(s), .. } =>
                take(&a.name, "client_secret", s, &["auth", "client_secret"], "OAuth client secret")?,
            crate::config::Auth::Token { token: Some(t), .. } => take(&a.name, "password", t, &["auth", "token"], "API token")?,
            _ => {}
        }
        for (key, d) in [("cal", &a.cal), ("dav", &a.dav)] {
            if let Some(p) = d.as_ref().and_then(|d| d.password.clone()) {
                take(&a.name, key, &p, &[key, "password"], if key == "dav" { "contacts password" } else { "calendars password" })?;
            }
        }
    }
    for d in &cfg.dav {
        if let Some(p) = &d.password {
            take(&d.name, "password", p, &["password"], "password")?;
        }
    }
    Ok(())
}

/// Remove the account, its index and saved credentials. Purge additionally
/// deletes the managed Maildir. Attached archives always stay on disk.
pub fn remove_account(paths: &Paths, name: &str, purge: bool) -> Result<(Config, Option<std::path::PathBuf>, Option<&'static str>)> {
    let profile = crate::store::verify::profile_lock(paths)?;
    profile.try_lock().context("Another Thurn process is using this profile. Stop syncing there before removing an account.")?;
    let original = read_config_text(&paths.config_file)?;
    let cfg = validate_text(&original)?;
    anyhow::ensure!(!cfg.dav.iter().any(|d| d.oauth_account.as_deref() == Some(name))
        && !cfg.accounts.iter().filter(|a| a.name != name).any(|a| [&a.dav, &a.cal].into_iter().flatten()
            .any(|d| d.oauth_account.as_deref() == Some(name))),
        "Another calendar or address book uses this sign-in. Change its sign-in before removing this account.");
    let local = cfg.local.iter().any(|l| l.name == name);
    let purge = purge && !local;
    let text = without_account_text(&original, name)?;
    let remaining = validate_text(&text)?;
    // Check configuration writability before committing the removal.
    drop(stage(&ConfigEdit::lock(&paths.config_file)?.path, text.as_bytes())?);
    let dir = paths.mail_locations()?.0.remove(name);
    let warning = crate::store::deletion::remove(paths, name, &original, &text, local, purge)?;
    Ok((remaining, dir, warning))
}

#[derive(Serialize, Deserialize)]
struct Bundle {
    version: u32,
    config: String,
    tokens: BTreeMap<String, String>,
    /// Secure credentials keyed by kind and account name.
    #[serde(default)]
    secrets: BTreeMap<String, String>,
    #[serde(default)]
    scoped_contacts: Vec<String>,
}

/// Bundle the config and OAuth tokens in one passphrase-encrypted age file.
pub fn export(paths: &Paths, file: &Path, passphrase: &str) -> Result<usize> {
    let held = store_key::lock(paths)?;
    let config = std::fs::read_to_string(&paths.config_file).context("no config to export")?;
    let cfg = validate_text(&config)?;
    let tokens = held.backup(&cfg)?;
    // Include credentials stored outside the config file.
    let mut secrets = BTreeMap::new();
    let mut scoped_contacts = Vec::new();
    for name in cfg.accounts.iter().map(|a| &a.name).chain(cfg.dav.iter().map(|d| &d.name)) {
        for kind in ["password", "dav", "cal"] {
            if let Some((p, legacy)) = crate::secrets::lookup_entry(kind, name)? {
                if kind == "dav" && !legacy { scoped_contacts.push(name.clone()); }
                secrets.insert(format!("{kind}:{name}"), p);
            }
        }
    }
    for acct in cfg.accounts.iter().filter(|a| a.has_stored_client_secret()) {
        let secret = crate::oauth::stored_client_secret(acct)?;
        secrets.insert(format!("client_secret:{}", acct.name), crate::oauth::encode_client_secret(acct, &secret)?);
    }
    let n = tokens.len() + secrets.len();
    drop(held);
    let plain = serde_json::to_vec(&Bundle { version: 2, config, tokens, secrets, scoped_contacts })?;
    let mut recipient = age::scrypt::Recipient::new(passphrase.to_owned().into());
    if cfg!(test) {
        recipient.set_work_factor(10);
    }
    let enc = age::encrypt(&recipient, &plain)?;
    write_private(file, &enc)?;
    Ok(n)
}

/// Restore credentials and settings from an export. Forced replacement backs up config.toml.
/// Warnings identify stale sign-ins excluded from the restore.
pub fn import(paths: &Paths, file: &Path, passphrase: &str, force: bool) -> Result<(Config, Vec<String>)> {
    let enc = std::fs::read(file)?;
    let plain = age::decrypt(&age::scrypt::Identity::new(passphrase.to_owned().into()), &enc)
        .map_err(|e| anyhow::anyhow!("cannot decrypt {} (wrong passphrase?): {e}", file.display()))?;
    let b: Bundle = serde_json::from_slice(&plain).context("not a thurn-cli export")?;
    restore_bundle(paths, b, force)
}

fn restore_bundle(paths: &Paths, mut b: Bundle, force: bool) -> Result<(Config, Vec<String>)> {
    anyhow::ensure!(matches!(b.version, 1 | 2), "Unsupported backup version {}", b.version);
    let cfg: Config = toml::from_str(&b.config).context("Invalid backup configuration")?;
    if let Some(owner) = store_key::owners(&cfg).find(|name| !store_key::safe(name)) {
        bail!("Cannot restore an unsafe account key ({owner:?}). Add the account again in Settings.");
    }
    Config::validate_structure(&cfg).context("Invalid backup configuration")?;
    cfg.validate_transports(None).context("Insecure backup configuration")?;
    // Older backups may contain inline credentials. Extract them before
    // writing even the staged configuration.
    let cfg = {
        let mut doc = b.config.parse::<toml_edit::DocumentMut>()?;
        visit_passwords(&cfg, |name, kind, value, path, _| {
            let mut table: &mut dyn toml_edit::TableLike = find_account(&mut doc, name)?;
            let (field, parents) = path.split_last().context("Missing credential field")?;
            for parent in parents {
                table = table.get_mut(parent).and_then(|v| v.as_table_like_mut()).context("Missing credential section")?;
            }
            anyhow::ensure!(table.remove(field).is_some(), "Missing credential field");
            let value = if kind == "client_secret" {
                table.insert("client_secret_stored", toml_edit::value(true));
                crate::oauth::encode_client_secret(cfg.account(name)?, value)?
            } else {
                value.to_owned()
            };
            b.secrets.insert(format!("{kind}:{name}"), value);
            if kind == "dav" { b.scoped_contacts.push(name.to_owned()); }
            Ok(())
        })?;
        b.config = doc.to_string();
        validate_text(&b.config)?
    };
    let legacy = Inventory::new(store_key::owners(&cfg));
    let mut skipped = Vec::new();
    let mut grants = Vec::new();
    for (name, value) in b.tokens {
        let key = if b.version == 1 {
            match legacy.ring.get(&name) {
                Some(None) => bail!("Ambiguous token name {name:?}"),
                Some(key) => key.clone(),
                None => None,
            }
        } else {
            Key::parse(&name).filter(|k| store_key::owners(&cfg).any(|a| crate::config::account_id(a).to_string() == k.account))
        };
        let Some(key) = key else {
            skipped.push(format!("Skipped the sign-in token {name:?}: the backup has no account for it."));
            continue;
        };
        let token = if b.version == 1 { serde_json::from_str(&value)? }
            else { Entry::decode(&key, value.as_bytes())?.token };
        grants.push((key.clone(), serde_json::to_string(&Entry::fresh(&key,token))?));
    }
    for acct in cfg.accounts.iter().filter(|a| a.has_stored_client_secret()) {
        let secret = b.secrets.get(&format!("client_secret:{}", acct.name)).context("Missing OAuth client secret in backup")?;
        crate::oauth::decode_client_secret(acct, secret)?;
    }
    for key in b.secrets.keys() {
        let (kind, name) = key.split_once(':').context("Invalid credential name in backup")?;
        anyhow::ensure!(
            (matches!(kind, "password" | "dav" | "cal") && (cfg.accounts.iter().any(|a| a.name == name) || cfg.dav.iter().any(|d| d.name == name)))
                || (kind == "client_secret" && cfg.accounts.iter().any(|a| a.name == name && a.has_stored_client_secret())),
            "Unrecognized backup credential {key:?}"
        );
    }
    let dir = paths.config_file.parent().context("Missing configuration directory")?;
    crate::platform::permissions::private_dir().recursive(true).create(dir)?;
    let profile = crate::store::verify::profile_lock(paths)?;
    profile.try_lock().context("Stop syncing before restoring accounts")?;
    // Serialize restores that share this configuration and token store.
    let _lock = {
        let dir = crate::platform::filesystem::directory_lock(dir, "restore.lock")?;
        dir.lock()?;
        dir
    };
    let _location = crate::store::rename::restore_location_lock(paths, &cfg)?;
    let file = ConfigEdit::lock(&paths.config_file)?;
    let config = stage(&file.path, b.config.as_bytes())?.into_temp_path();
    let old = match std::fs::read(&file.path) {
        Ok(_) if !force => bail!("{} exists; use --force to replace it (a .bak copy is kept)", paths.config_file.display()),
        Ok(data) => Some(data),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let held = store_key::lock(paths)?;
    if let Some(previous) = old.as_deref().and_then(|data| std::str::from_utf8(data).ok()).and_then(|s| validate_text(s).ok()) {
        let owners = store_key::owners(&previous).chain(store_key::owners(&cfg)).collect::<std::collections::BTreeSet<_>>();
        Inventory::profile(paths, owners)?.preserve(&held)?;
    }
    let mut tokens = Vec::new();
    for (key, value) in grants {
        let previous = store_key::read(paths, &key)?;
        #[cfg(windows)]
        {
            let path = paths.credentials().join(format!("{}.json", key.name()));
            let incoming = stage(&path, &crate::oauth::encode_token(value.as_bytes())?)?;
            let backup = if previous.is_some() { Some(stage(&path, &std::fs::read(&path)?)?.into_temp_path()) } else { None };
            tokens.push((path, incoming, backup));
        }
        #[cfg(unix)]
        {
            drop(previous);
            tokens.push((key.name(),value));
        }
    }
    crate::store::rename::restore_maildirs(paths, &cfg)?;
    #[cfg(windows)]
    let mut installed = Vec::new();
    let mut keyring = Vec::new();
    let install = || -> Result<(Config, Vec<String>)> {
        for (key, secret) in &b.secrets {
            let (kind, name) = key.split_once(':').context("Invalid credential name in backup")?;
            let legacy = kind == "dav" && !b.scoped_contacts.iter().any(|n| n == name);
            restore_secret(kind, name, secret, legacy, &mut keyring)?;
        }
        #[cfg(windows)]
        for (path, incoming, backup) in tokens {
            incoming.persist(&path)?;
            installed.push((path, backup));
        }
        #[cfg(unix)]
        for (name, token) in tokens {
            restore_secret(store_key::KIND, &name, &token, false, &mut keyring)?;
        }
        if let Some(old) = old {
            let backup = paths.config_file.with_extension("toml.bak");
            stage(&backup, &old)?.persist(&backup)?;
        }
        if force {
            config.persist(&file.path)?;
        } else {
            config.persist_noclobber(&file.path)?;
        }
        Ok((cfg, skipped))
    };
    match install() {
        Ok(result) => Ok(result),
        Err(error) => {
            let mut recovery = Vec::new();
            for (kind, name, previous) in keyring.into_iter().rev() {
                let result = match previous {
                    Some((secret, legacy)) => crate::secrets::set_entry(&kind, &name, &secret, legacy),
                    None => crate::secrets::delete(&kind, &name),
                };
                if let Err(e) = result {
                    recovery.push(format!("keyring entry {kind}:{name}: {e:#}"));
                }
            }
            #[cfg(windows)]
            for (path, previous) in installed.into_iter().rev() {
                if let Some(file) = previous {
                    if let Err(e) = file.persist(&path) {
                        let cause = e.error;
                        let backup = e.path.keep().map(|p| p.display().to_string()).unwrap_or_else(|e| e.to_string());
                        recovery.push(format!("{}: {cause}. Previous token: {backup}", path.display()));
                    }
                } else if let Err(e) = std::fs::remove_file(&path) {
                    recovery.push(format!("{}: {e}", path.display()));
                }
            }
            if !recovery.is_empty() {
                return Err(error.context(format!("Credential recovery requires attention: {}", recovery.join(", "))));
            }
            Err(error)
        }
    }
}

fn restore_secret(
    kind: &str, name: &str, secret: &str, legacy: bool,
    changed: &mut Vec<(String, String, Option<(String, bool)>)>,
) -> Result<()> {
    let previous = crate::secrets::lookup_entry(kind, name)?;
    crate::secrets::set_entry(kind, name, secret, legacy)?;
    changed.push((kind.into(), name.into(), previous));
    anyhow::ensure!(
        crate::secrets::lookup_entry(kind, name)?.is_some_and(|(v, flag)| v == secret && flag == legacy),
        "Could not verify the restored credential"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    fn two_accounts(path: &Path) -> Result<()> {
        let account = |name: &str| format!("[[dav]]\nname='{name}'\nkind='caldav'\nurl='https://{name}.example.org'\nuser='me'\n");
        write_private(path, (account("a") + &account("b")).as_bytes())?;
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn config_symlink_is_preserved() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = tempfile::tempdir()?;
        let real = tmp.path().join("real/settings");
        let link = tmp.path().join("profile/config.toml");
        two_accounts(&real)?;
        std::fs::create_dir(link.parent().unwrap())?;
        symlink("../real/settings", &link)?;
        update(&link, "a", &[(vec!["display_name"], Value::Str("Calendar".into()))])?;
        assert!(link.is_symlink());
        assert_eq!(get(&real, "a", &["display_name"]).as_deref(), Some("Calendar"));
        assert_eq!(std::fs::metadata(&real)?.permissions().mode() & 0o777, 0o600);
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o400))?;
        assert!(add_search(&link, "new", "subject:today").is_err());
        assert!(link.is_symlink());
        std::fs::remove_file(&real)?;
        assert!(add_search(&link, "new", "subject:today").is_err());
        assert!(link.is_symlink() && !real.exists());
        Ok(())
    }

    #[test]
    fn concurrent_edits_are_serialized() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("config.toml");
        two_accounts(&file)?;
        #[cfg(unix)]
        let alias = tmp.path().join("alias.toml");
        #[cfg(unix)]
        std::os::unix::fs::symlink("config.toml", &alias)?;
        #[cfg(not(unix))]
        let alias = file.clone();
        let gate = std::sync::Arc::new(std::sync::Barrier::new(2));
        let workers = [("a", file.clone()), ("b", alias)].map(|(key, path)| {
            let gate = gate.clone();
            std::thread::spawn(move || -> Result<()> {
                gate.wait();
                for n in 0..50 {
                    update(&path, key, &[(vec!["display_name"], Value::Str(format!("{key}-{n}")))])?;
                }
                Ok(())
            })
        });
        for worker in workers { worker.join().unwrap()?; }
        let cfg = Config::load(&file)?;
        for key in ["a", "b"] {
            assert_eq!(cfg.account_key(&format!("{key}-49"))?, key);
        }
        Ok(())
    }

    #[test]
    fn editor_does_not_block_or_replace_a_concurrent_save() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("config.toml");
        two_accounts(&file)?;
        let err = edit_config(&file, |draft| {
            std::fs::write(draft, "# unsaved edit\n")?;
            add_search(&file, "concurrent", "subject:today")?;
            Ok(())
        }).unwrap_err();
        assert!(err.to_string().contains("changed while editing"));
        assert!(std::fs::read_to_string(file)?.contains("concurrent"));
        Ok(())
    }

    #[test]
    fn first_account_can_enable_incoming_daemon_scans() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[filters]\nspam='off'\n")?;
        let spec = Spec { enable_clamd: true, name: "work".into(), email: "test@example.org".into(),
            jmap_url: Some("https://mail.example.org".into()), password_cmd: Some("example-command".into()),
            ..Default::default() };
        let cfg = add(&path, &spec)?;
        assert_eq!(cfg.filters.virus, crate::config::ClamMode::Daemon);
        assert!(cfg.filters.scan_incoming());
        assert_eq!(cfg.filters.spam, crate::config::FilterMode::Off);
        Ok(())
    }

    #[test]
    fn can_fix_one_insecure_account_at_a_time_without_saving_a_downgrade() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let account = |name: &str| format!(
            "[[dav]]\nname='{name}'\nkind='caldav'\nurl='http://{name}.example.org'\nuser='me'\n"
        );
        std::fs::write(&path, account("a") + &account("b"))?;
        let edit = |name: &str, scheme: &str| {
            update(&path, name, &[(vec!["url"], Value::Str(format!("{scheme}://{name}.example.org")))])
        };
        edit("a", "https")?;
        let saved = std::fs::read(&path)?;
        assert!(edit("a", "http").is_err());
        assert_eq!(std::fs::read(&path)?, saved);
        Config::validate(&edit("b", "https")?)
    }

    #[test]
    fn removing_a_mail_account_unmaps_it_from_calendars() {
        let dir = std::env::temp_dir().join(format!("thurn-unmap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let acct = |n: &str| format!("[[account]]\nname = \"{n}\"\n[[account.identity]]\naddress = \"me@{n}.example\"\n[account.imap]\nhost = \"h\"\nuser = \"me\"\n[account.auth]\nmethod = \"password\"\npassword = \"x\"\n");
        let dav = |n: &str, m: &str| format!("[[dav]]\nname = \"{n}\"\nkind = \"caldav\"\nurl = \"https://dav.example/\"\nuser = \"me\"\nmail_accounts = {m}\n");
        std::fs::write(&path, format!("{}{}{}{}", acct("a"), format!("{}[account.cal]\nmail_accounts = [\"a\"]\n", acct("b")), dav("only", "[\"a\"]"), dav("both", "[\"a\", \"b\"]"))).unwrap();
        let cfg = super::remove(&path, "a").unwrap();
        assert!(cfg.account("b").unwrap().cal.as_ref().unwrap().mail_accounts.is_empty());
        let mapped = |n: &str| cfg.dav.iter().find(|d| d.name == n).unwrap().mail_accounts.clone();
        assert_eq!(mapped("only"), Some(vec![]), "an emptied list stays explicit");
        assert_eq!(mapped("both"), Some(vec!["b".to_string()]));
        let cfg = super::remove(&path, "b").unwrap();
        assert!(cfg.accounts.is_empty() && cfg.dav.iter().all(|d| d.mail_accounts == Some(vec![])));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn signatures_move_rename_remove() {
        let dir = std::env::temp_dir().join(format!("thurn-sig-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "# keep me\n[[account]]\nname = \"a\"\n[[account.identity]]\naddress = \"me@a.example\"\nname = \"Me\"\nsignature = \"Me\\nAcme\"\nsignature_html = \"<b>Me</b>\"\n[[account.identity]]\naddress = \"*@alias.example\"\nsignature = \"Me\\nAcme\"\nsignature_html = \"<b>Me</b>\"\n[account.imap]\nhost = \"h\"\nuser = \"me\"\n[account.auth]\nmethod = \"password\"\npassword = \"x\"\n",
        )
        .unwrap();
        assert!(super::migrate_signatures(&path).unwrap());
        let cfg = crate::config::Config::load(&path).unwrap();
        assert_eq!(cfg.signatures.len(), 1, "the same signature once");
        assert_eq!(cfg.signatures[0].name, "Me");
        let ids = &cfg.accounts[0].identities;
        assert!(ids.iter().all(|i| i.use_signature.as_deref() == Some("Me") && i.signature.is_none()));
        assert_eq!(cfg.signature_for(&ids[1]).unwrap(), ("Me\nAcme".to_string(), Some("<b>Me</b>".to_string())));
        assert!(!super::migrate_signatures(&path).unwrap(), "only once");
        let (_, n) = super::add_signature(&path).unwrap();
        assert_eq!(n, "Signature");
        let cfg = super::set_signature(&path, "Me", "Work", "Me at work", None).unwrap();
        assert_eq!(cfg.accounts[0].identities[0].use_signature.as_deref(), Some("Work"), "renames follow");
        assert!(super::set_signature(&path, "Signature", "Work", "x", None).is_err(), "names are unique");
        let cfg = super::remove_signature(&path, "Work").unwrap();
        assert!(cfg.accounts[0].identities.iter().all(|i| i.use_signature.is_none()));
        assert!(std::fs::read_to_string(&path).unwrap().starts_with("# keep me"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_get_and_identities() {
        let dir = std::env::temp_dir().join(format!("thurn-acct-upd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "# my comment\n[[account]]\nname = \"a\"\n[[account.identity]]\naddress = \"me@a.example\"\n[account.imap]\nhost = \"imap.a.example\" # the server\nuser = \"me\"\n[account.auth]\nmethod = \"password\"\npassword = \"x\"\n",
        )
        .unwrap();
        update(
            &path,
            "a",
            &[
                (vec!["imap", "host"], Value::Str("imap2.a.example".into())),
                (vec!["imap", "port"], Value::Int(1993)),
                (vec!["identity", "0", "sign"], Value::Bool(true)),
                (vec!["color"], Value::Str("#123456".into())),
                (vec!["sync", "watch"], Value::List(vec!["INBOX".into(), "Sent".into()])),
            ],
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# my comment"), "comments kept: {text}");
        assert_eq!(get(&path, "a", &["imap", "host"]).as_deref(), Some("imap2.a.example"));
        assert_eq!(get(&path, "a", &["imap", "port"]).as_deref(), Some("1993"));
        assert_eq!(get(&path, "a", &["identity", "0", "sign"]).as_deref(), Some("true"));
        assert_eq!(get(&path, "a", &["sync", "watch"]).as_deref(), Some("INBOX, Sent"));
        assert_eq!(get(&path, "a", &["color"]).as_deref(), Some("#123456"));
        let before = std::fs::read_to_string(&path).unwrap();
        assert!(update(&path, "a", &[(vec!["imap", "port"], Value::Str("lots".into()))]).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        // An empty account name selects global settings.
        let cfg = update(&path, "", &[(vec!["logging", "level"], Value::Str("debug".into())), (vec!["logging", "redact"], Value::Bool(false))]).unwrap();
        assert_eq!(cfg.logging.level.as_deref(), Some("debug"));
        assert!(!cfg.logging.redact());
        let cfg = update(&path, "a", &[(vec!["identity", "0", "calendar"], Value::Str("a/Work".into()))]).unwrap();
        assert_eq!(cfg.accounts[0].identities[0].calendar.as_deref(), Some("a/Work"));
        update(&path, "a", &[(vec!["color"], Value::Remove)]).unwrap();
        assert_eq!(get(&path, "a", &["color"]), None);
        // Every account must retain at least one identity.
        let cfg = add_identity(&path, "a", "alias@a.example", Some("Alias")).unwrap();
        assert_eq!(cfg.accounts[0].identities.len(), 2);
        assert_eq!(get(&path, "a", &["identity", "1", "name"]).as_deref(), Some("Alias"));
        let cfg = remove_identity(&path, "a", 1).unwrap();
        assert_eq!(cfg.accounts[0].identities.len(), 1);
        assert!(remove_identity(&path, "a", 0).is_err());
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&path).unwrap().permissions()) & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }

    use super::*;

    fn tmp(tag: &str) -> Paths {
        let dir = std::env::temp_dir().join(format!("thurn-acct-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Paths { config_file: dir.join("config.toml"), data_dir: dir.join("data") }
    }

    #[test]
    fn google_auth_switch_keeps_mail_and_disables_dav_until_reenabled() {
        let paths = tmp("google-auth");
        let path = &paths.config_file;
        let mut spec = Spec {
            name: "google".into(), email: "me@example.org".into(),
            preset_services: Some(PresetServices { contacts: true, calendars: true }),
            client_secret: Some("original-secret".into()),
            ..Default::default()
        };
        spec.apply_preset(Preset::Google, Some("original-id".into())).unwrap();
        let cfg = add(path, &spec).unwrap();
        let key = &cfg.accounts[0].name;
        let leaf = cfg.accounts[0].maildir_leaf();
        assert_eq!(crate::oauth::stored_client_secret(&cfg.accounts[0]).unwrap(), "original-secret");
        assert!(!std::fs::read_to_string(path).unwrap().contains("original-secret"));
        let cfg = change_mail_auth(path, key, "password", "test-password", None).unwrap();
        let mail = cfg.account(key).unwrap();
        assert!(mail.mail_enabled && mail.google_server());
        assert!(!crate::secrets::contains("client_secret", key));
        assert!(matches!(mail.auth, crate::config::Auth::Password { .. }));
        assert!(crate::addressbook::accounts(&cfg).is_empty());
        assert!(crate::calendar::accounts(&cfg).is_empty());
        let before = std::fs::read_to_string(path).unwrap();
        assert!(!before.contains("original-secret"));
        assert!(change_mail_auth(path, key, "oauth2", "id", None).is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), before);
        let cfg = change_mail_auth(path, key, "oauth2", "id", Some("secret")).unwrap();
        let mail = cfg.account(key).unwrap();
        assert_eq!(mail.maildir_leaf(), leaf);
        assert!(matches!(&mail.auth, crate::config::Auth::Oauth2 { client_id: Some(id), client_secret: None, .. }
            if id == "id"));
        assert_eq!(crate::oauth::stored_client_secret(mail).unwrap(), "secret");
        assert_eq!(mail.cal.as_ref().unwrap().enabled, Some(false));
        assert_eq!(mail.dav.as_ref().unwrap().enabled, Some(false));
        assert!(!std::fs::read_to_string(path).unwrap().contains("test-password"));
        let result = change_mail_auth(path, key, "oauth2", "", None);
        assert_eq!(result.is_ok(), crate::oauth::default_client_id(crate::config::Provider::Google).is_some());
        if let Ok(cfg) = result {
            assert!(matches!(cfg.account(key).unwrap().auth, crate::config::Auth::Oauth2 {
                client_id: None, client_secret: None, ..
            }));
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn google_calendar_only_uses_calendar_consent_without_a_mail_worker() {
        let paths = tmp("google-calendar-only");
        let mut spec = Spec {
            name: "work".into(), email: "me@company.example".into(),
            mail_disabled: true,
            preset_services: Some(PresetServices { contacts: false, calendars: true }),
            ..Default::default()
        };
        spec.apply_preset(Preset::Google, Some("test-client".into())).unwrap();
        spec.client_secret = Some("test-secret".into());
        let cfg = add(&paths.config_file, &spec).unwrap();
        assert_eq!(cfg.mail_accounts().count(), 0);
        assert!(crate::addressbook::accounts(&cfg).is_empty());
        assert_eq!(crate::calendar::accounts(&cfg).len(), 1);
        let signup = crate::oauth::begin(&cfg.accounts[0], false, &cfg).unwrap();
        let url = reqwest::Url::parse(&signup.url).unwrap();
        assert!(url.query_pairs().any(|(k, v)| k == "client_id" && v == "test-client"));
        assert!(!signup.url.contains("test-secret"));
        let (_, scope) = url.query_pairs().find(|(k, _)| k == "scope").unwrap();
        assert_eq!(scope, "https://www.googleapis.com/auth/calendar");
        assert_eq!(doctor_plan(&cfg).len(), 1);
        let (tx, rx) = std::sync::mpsc::channel();
        let _engine = crate::sync::Engine::start(&cfg, &paths, tx, true).unwrap();
        assert!(matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected)));
        assert!(crate::compose::Draft::new(&cfg, "work").is_err());
        let _ = std::fs::remove_dir_all(paths.config_file.parent().unwrap());
    }

    #[test]
    fn microsoft_setup_enables_only_the_selected_services() {
        for mail in [false, true] {
            for contacts in [false, true] {
                for calendars in [false, true] {
                    let mut spec = Spec {
                        name: "work".into(), email: "user@example.org".into(),
                        mail_disabled: !mail, graph_send: true, graph_receive: true,
                        preset_services: Some(PresetServices { contacts, calendars }),
                        ..Default::default()
                    };
                    spec.apply_preset(Preset::Microsoft, Some("test-client".into())).unwrap();
                    if !(mail || contacts || calendars) {
                        assert!(spec.to_toml().unwrap_err().to_string().contains("Choose Mail, Contacts, or Calendars"));
                        continue;
                    }
                    let cfg = validate_text(&spec.to_toml().unwrap()).unwrap();
                    assert_eq!(cfg.mail_accounts().count(), usize::from(mail));
                    assert_eq!(crate::addressbook::accounts(&cfg).len(), usize::from(contacts));
                    assert_eq!(crate::calendar::accounts(&cfg).len(), usize::from(calendars));
                    let signup = crate::oauth::begin(&cfg.accounts[0], true, &cfg).unwrap();
                    let url = reqwest::Url::parse(&signup.url).unwrap();
                    let (_, scope) = url.query_pairs().find(|(k, _)| k == "scope").unwrap();
                    for (permission, enabled) in [("Mail.ReadWrite", mail), ("Mail.Send", mail), ("Contacts.ReadWrite", contacts), ("Calendars.ReadWrite", calendars)] {
                        assert_eq!(scope.contains(permission), enabled, "{scope}");
                    }
                    assert!(scope.contains("offline_access") && !scope.contains("outlook.office.com"));
                }
            }
        }
    }

    #[test]
    fn generic_jmap_service_choices_survive_account_creation() {
        let mut spec = Spec { name: "work".into(), email: "user@example.org".into(),
            jmap_url: Some("https://mail.example.org".into()), password_cmd: Some("example-command".into()),
            ..Default::default() };
        assert!(spec.set_jmap_services(false, true, false).is_err());
        assert!(spec.set_jmap_services(true, true, true).is_err());

        for (native, contacts, calendars) in [(true, true, true), (false, true, true), (false, true, false), (true, false, false)] {
            let paths = tmp(&format!("generic-jmap-{native}-{contacts}-{calendars}"));
            spec.carddav_url = Some("https://contacts.example.org/".into());
            spec.caldav_url = calendars.then(|| "https://calendar.example.org/".into());
            spec.calendar_mail_accounts = vec!["work".into()];
            spec.mail_disabled = calendars;
            spec.set_jmap_services(native, contacts, calendars).unwrap();
            add(&paths.config_file, &spec).unwrap();
            let cfg = Config::load(&paths.config_file).unwrap();
            let account = cfg.account(cfg.account_key("work").unwrap()).unwrap();
            assert_eq!(cfg.mail_accounts().count(), usize::from(!spec.mail_disabled));
            assert_eq!(account.jmap_base(), Some("https://mail.example.org"));
            assert_eq!(account.jmap_contacts(), native);
            assert_eq!(account.dav.as_ref().unwrap().url.as_deref(), (!native).then_some("https://contacts.example.org/"));
            assert_eq!(!crate::addressbook::accounts(&cfg).is_empty(), contacts);
            assert_eq!(!crate::calendar::accounts(&cfg).is_empty(), calendars);
            assert_eq!(account.cal.as_ref().and_then(|c| c.url.as_deref()), calendars.then_some("https://calendar.example.org/"));
            assert_eq!(account.cal.as_ref().is_some_and(|c| c.mail_accounts == [account.name.as_str()]), calendars);
            std::fs::remove_dir_all(paths.config_file.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn fastmail_jmap_service_defaults_and_consent() {
        let mut spec = Spec { name: "fm".into(), email: "test@example.org".into(),
            jmap_url: Some("https://api.fastmail.com".into()), ..Default::default() };
        spec.apply_preset(Preset::Fastmail, Some("test-client".into())).unwrap();
        let cfg = validate_text(&spec.to_toml().unwrap()).unwrap();
        let account = &cfg.accounts[0];
        assert!(account.jmap_contacts());
        assert_eq!(account.cal.as_ref().unwrap().url, thurn_dav::preset("fastmail.com", thurn_dav::Kind::Calendars));
        let signin = crate::oauth::begin(account, false, &cfg).unwrap();
        let url = reqwest::Url::parse(&signin.url).unwrap();
        let scope = url.query_pairs().find(|(k, _)| k == "scope").unwrap().1;
        assert!(scope.contains("scope:contacts") && scope.contains("scope:calendars"));
        let resources: Vec<_> = url.query_pairs().filter(|(k, _)| k == "resource").map(|(_, v)| v).collect();
        assert_eq!(resources, ["https://api.fastmail.com/jmap/session", "https://caldav.fastmail.com"]);

        spec.contacts_disabled = true;
        spec.caldav_url = None;
        let cfg = validate_text(&spec.to_toml().unwrap()).unwrap();
        assert!(crate::addressbook::accounts(&cfg).is_empty() && crate::calendar::accounts(&cfg).is_empty());
        assert!(cfg.accounts[0].jmap_contacts());
    }

    #[test]
    fn fastmail_native_calendar_uses_jmap_resource_for_either_mail_protocol() {
        for jmap_mail in [true, false] {
            let mut spec = Spec {
                name: "fastmail".into(), email: "me@example.org".into(), jmap_calendars: true,
                jmap_url: jmap_mail.then(|| "https://api.fastmail.com".into()), ..Default::default()
            };
            spec.apply_preset(Preset::Fastmail, Some("fixture".into())).unwrap();
            spec.set_fastmail_services(false, false, true).unwrap();
            let cfg = validate_text(&spec.to_toml().unwrap()).unwrap();
            let a = &cfg.accounts[0];
            assert!(a.jmap_calendars() && a.cal.as_ref().unwrap().url.is_none());
            assert_eq!(a.jmap_base(), Some("https://api.fastmail.com"));
            let signin = crate::oauth::begin(a, false, &cfg).unwrap();
            let url = reqwest::Url::parse(&signin.url).unwrap();
            let resources: Vec<_> = url.query_pairs().filter(|(k, _)| k == "resource").map(|(_, v)| v).collect();
            assert!(resources.iter().any(|r| r == "https://api.fastmail.com/jmap/session"));
            assert!(!resources.iter().any(|r| r == "https://caldav.fastmail.com"));
            assert!(doctor_plan(&cfg).iter().any(|step| matches!(step.kind, StepKind::JmapCalendars(_))));
        }
    }

    #[test]
    fn fastmail_contact_protocol_is_independent_of_incoming_mail() {
        for jmap_mail in [false, true] {
            for jmap_contacts in [false, true] {
                let mut spec = Spec { name: "fm".into(), email: "test@example.org".into(),
                    jmap_url: jmap_mail.then(|| "https://api.fastmail.com".into()), ..Default::default() };
                spec.apply_preset(Preset::Fastmail, Some("fixture".into())).unwrap();
                spec.set_fastmail_services(jmap_contacts, true, true).unwrap();
                let cfg = validate_text(&spec.to_toml().unwrap()).unwrap();
                let a = &cfg.accounts[0];
                assert_eq!(a.is_jmap(), jmap_mail);
                assert_eq!(a.jmap_contacts(), jmap_contacts);
                let signin = crate::oauth::begin(a, false, &cfg).unwrap();
                let url = reqwest::Url::parse(&signin.url).unwrap();
                let has = |resource: &str| url.query_pairs().any(|(k, v)| k == "resource" && v == resource);
                assert_eq!(has("imap.fastmail.com"), !jmap_mail);
                assert_eq!(has("https://api.fastmail.com/jmap/session"), jmap_mail || jmap_contacts);
                assert_eq!(has("https://carddav.fastmail.com"), !jmap_contacts);
                assert!(has("https://caldav.fastmail.com"));
                if jmap_contacts { assert_eq!(a.jmap_base(), Some("https://api.fastmail.com")); }

                spec.set_fastmail_services(jmap_contacts, false, false).unwrap();
                let cfg = validate_text(&spec.to_toml().unwrap()).unwrap();
                assert_eq!(cfg.accounts[0].jmap_contacts(), jmap_contacts);
                assert!(crate::addressbook::accounts(&cfg).is_empty() && crate::calendar::accounts(&cfg).is_empty());
            }
        }
    }

    #[test]
    fn fastmail_jmap_credentials_and_dav_choices() {
        let mut s = Spec { name: "fm".into(), email: "person@custom.example".into(),
            jmap_url: Some("https://api.fastmail.com".into()),
            carddav_url: Some("https://carddav.fastmail.com".into()), ..Default::default() };
        s.apply_preset(Preset::Fastmail, None).unwrap();
        let cfg = validate_text(&s.to_toml().unwrap()).unwrap();
        let a = cfg.account(cfg.account_key("fm").unwrap()).unwrap();
        assert!(a.fastmail_server() && a.is_jmap() && a.smtp.is_none());
        assert!(a.cal.is_some() && a.dav.is_some() && !a.jmap_contacts());
        assert!(matches!(a.auth, crate::config::Auth::Oauth2 { provider: crate::config::Provider::Fastmail, .. }));
        s.api_token = true;
        s.oauth = None;
        s.password_cmd = Some("get-token".into());
        let cfg = validate_text(&s.to_toml().unwrap()).unwrap();
        assert!(matches!(&cfg.accounts[0].auth, crate::config::Auth::Token { token_cmd: Some(cmd), .. } if cmd == "get-token"));
    }

    #[test]
    fn add_remove_keeps_comments() {
        let p = tmp("addrm");
        let mut s = Spec {
            name: "home".into(),
            email: "me@example.com".into(),
            display_name: Some("Me \"Quoted\"".into()),
            imap_host: "imap.example.com".into(),
            smtp_host: "smtp.example.com".into(),
            password_cmd: Some("pass show mail/home".into()),
            ..Default::default()
        };
        let cfg = add(&p.config_file, &s).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |f: &Path| std::fs::metadata(f).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&p.config_file), 0o600, "config holds passwords: owner-only");
            std::fs::set_permissions(&p.config_file, std::fs::Permissions::from_mode(0o644)).unwrap();
            remove(&p.config_file, "home").unwrap();
            assert_eq!(mode(&p.config_file), 0o600, "rewrites tighten a loose config");
            add(&p.config_file, &s).unwrap();
        }
        assert_eq!(cfg.accounts.len(), 1);
        assert_eq!(cfg.accounts[0].identities[0].name.as_deref(), Some("Me \"Quoted\""));
        s.name = "work".into();
        s.email = "me@company.com".into();
        s.password_cmd = None;
        s.imap_host.clear();
        s.smtp_host.clear();
        // Google app passwords support mail only. Browser sign-in requires a registration.
        let mut g = s.clone();
        assert_eq!(g.apply_preset(Preset::Google, None).is_ok(), crate::oauth::default_client_id(crate::config::Provider::Google).is_some());
        let mut g = Spec { password: Some("app".into()), ..s.clone() };
        g.apply_preset(Preset::Google, None).unwrap();
        assert!(g.oauth.is_none() && g.imap_host == "imap.gmail.com" && g.smtp_host == "smtp.gmail.com");
        let mut g = s.clone();
        g.apply_preset(Preset::Google, Some("id".into())).unwrap();
        assert_eq!(g.oauth, Some((crate::config::Provider::Google, Some("id".into()))));
        let built_in = crate::oauth::default_client_id(crate::config::Provider::Microsoft).is_some();
        assert_eq!(s.apply_preset(Preset::Microsoft, None).is_ok(), built_in);
        if !built_in { s.apply_preset(Preset::Microsoft, Some("test-client".into())).unwrap(); }
        assert!(!validate_text(&s.to_toml().unwrap()).unwrap().accounts[0].sends_through_graph());
        s.graph_send = true;
        s.microsoft_tenant = Some("organizations".into());
        let mut custom = s.clone();
        custom.apply_preset(Preset::Microsoft, Some("work-app".into())).unwrap();
        custom.client_secret = Some("test-value".into());
        let cfg = validate_text(&custom.to_toml().unwrap()).unwrap();
        assert!(matches!(&cfg.accounts[0].auth, crate::config::Auth::Oauth2 { client_id: Some(id), client_secret: None, client_secret_stored: true, tenant, .. }
            if id == "work-app" && tenant == "organizations"));
        let cfg = add(&p.config_file, &s).unwrap();
        assert!(cfg.accounts[1].sends_through_graph() && cfg.accounts[1].smtp.is_some());
        assert_eq!(cfg.accounts[1].imap.as_ref().unwrap().host, "outlook.office365.com");
        assert!(add(&p.config_file, &s).is_err(), "duplicate name refused");

        let before = std::fs::read_to_string(&p.config_file).unwrap();
        let home = cfg.account_key("home").unwrap();
        let with_rule = format!("{before}\n[[rule]]\nname = 'home only'\nwhen = 'is:unread'\naccount = '{home}'\nmark_read = true\n");
        std::fs::write(&p.config_file, &with_rule).unwrap();
        assert!(remove(&p.config_file, "home").unwrap_err().to_string().contains("home only"));
        assert_eq!(std::fs::read_to_string(&p.config_file).unwrap(), with_rule);
        std::fs::write(&p.config_file, &before).unwrap();
        let cfg = remove(&p.config_file, "home").unwrap();
        assert_eq!(cfg.accounts.iter().map(|a| a.label()).collect::<Vec<_>>(), ["work"]);
        let text = std::fs::read_to_string(&p.config_file).unwrap();
        assert!(text.contains("# thurn configuration"), "comments kept");
        let comments = |t: &str| t.lines().filter(|l| l.trim_start().starts_with('#')).count();
        assert_eq!(comments(&text), comments(&before), "no comment lost");
        remove(&p.config_file, "work").unwrap();  // Preserve the final table's comments at the end of the document.
        assert_eq!(comments(&std::fs::read_to_string(&p.config_file).unwrap()), comments(&before));
        assert!(remove(&p.config_file, "nope").is_err());
    }

    #[test]
    fn migrate_rotate_and_restore_oauth_registration() -> Result<()> {
        let p = tmp("client-secret");
        let original = r#"[[account]]
name = "legacy"
identity = [{address="user@example.org"}]
imap = {host="imap.gmail.com", user="me"}
auth = {method="oauth2", provider="google", client_id="custom", client_secret="inline-fixture"}
"#;
        let cfg = check_and_write(&p.config_file, original)?;
        assert_eq!(cfg.plain_passwords(), ["legacy: OAuth client secret"]);
        let legacy = p.data_dir.join("old.age");
        export(&p, &legacy, "backup")?;
        crate::secrets::fail_next_write();
        assert!(move_passwords_to_keyring(&p.config_file).is_err());
        assert_eq!(std::fs::read_to_string(&p.config_file)?, original);
        assert_eq!(move_passwords_to_keyring(&p.config_file)?.len(), 1);
        let text = std::fs::read_to_string(&p.config_file)?;
        assert!(!text.contains("inline-fixture"));
        let migrated = validate_text(&text)?;
        assert!(migrated.plain_passwords().is_empty());
        let acct = migrated.account("legacy")?;
        assert_eq!(crate::oauth::stored_client_secret(acct)?, "inline-fixture");
        let edits = [(vec!["auth", "client_secret"], Value::Str("replacement-fixture".into()))];
        crate::secrets::fail_next_write();
        assert!(update(&p.config_file, "legacy", &edits).is_err());
        assert_eq!(crate::oauth::stored_client_secret(acct)?, "inline-fixture");
        assert!(publish_client_secret(acct, "temporary", || bail!("config write failed")).is_err());
        assert_eq!(crate::oauth::stored_client_secret(acct)?, "inline-fixture");
        let changed = update(&p.config_file, "legacy", &edits)?;
        assert_eq!(crate::oauth::stored_client_secret(changed.account("legacy")?)?, "replacement-fixture");
        assert!(!std::fs::read_to_string(&p.config_file)?.contains("replacement-fixture"));
        let backup = p.data_dir.join("new.age");
        assert_eq!(export(&p, &backup, "backup")?, 1);
        let reset = update(&p.config_file, "legacy", &[(vec!["auth", "client_id"], Value::Remove)])?;
        assert!(!reset.account("legacy")?.has_stored_client_secret());
        assert!(!crate::secrets::contains("client_secret", "legacy"));

        for (file, expected) in [(legacy, "inline-fixture"), (backup, "replacement-fixture")] {
            let q = tmp(expected);
            crate::secrets::fail_next_write();
            assert!(import(&q, &file, "backup", false).is_err());
            assert!(!q.config_file.exists());
            let (cfg, _) = import(&q, &file, "backup", false)?;
            assert!(!std::fs::read_to_string(&q.config_file)?.contains(expected));
            assert_eq!(crate::oauth::stored_client_secret(cfg.account("legacy")?)?, expected);
            assert!(cfg.plain_passwords().is_empty());
            crate::secrets::delete("client_secret", "legacy")?;
            assert!(export(&q, &q.data_dir.join("missing.age"), "backup").is_err());
        }
        Ok(())
    }

    #[test]
    fn migrate_inline_password_only_after_secure_write() -> Result<()> {
        let p = tmp("inline-password");
        let original = r#"[[account]]
name = "legacy"
identity = [{address="user@example.org"}]
imap = {host="imap.example.org", user="me"}
auth = {method="password", password="synthetic-secret"}
"#;
        check_and_write(&p.config_file, original)?;
        crate::secrets::fail_next_write();
        assert!(move_passwords_to_keyring(&p.config_file).is_err());
        assert_eq!(std::fs::read_to_string(&p.config_file)?, original);
        assert_eq!(move_passwords_to_keyring(&p.config_file)?.len(), 1);
        assert!(!std::fs::read_to_string(&p.config_file)?.contains("synthetic-secret"));
        assert_eq!(crate::secrets::get("password", "legacy").as_deref(), Some("synthetic-secret"));
        Ok(())
    }

    #[test]
    fn failed_secret_writes_never_publish_credentials_or_change_auth() -> Result<()> {
        let p = tmp("credential-failure");
        let spec = Spec { name: "example".into(), email: "user@example.org".into(),
            imap_host: "imap.example.org".into(), password: Some("synthetic-password".into()), ..Default::default() };
        assert!(!spec.to_toml()?.contains("synthetic-password"));
        crate::secrets::fail_next_write();
        assert!(add(&p.config_file, &spec).is_err());
        assert!(!p.config_file.exists());
        let cfg = add(&p.config_file, &spec)?;
        let key = &cfg.accounts[0].name;
        let before = std::fs::read_to_string(&p.config_file)?;
        assert!(!before.contains("synthetic-password"));
        crate::secrets::fail_next_write();
        assert!(change_mail_auth(&p.config_file, key, "password", "replacement", None).is_err());
        assert_eq!(crate::secrets::get("password", key).as_deref(), Some("synthetic-password"));
        let dav = DavSpec { name: "contacts".into(), user: "user".into(), kind: "carddav".into(),
            url: "https://example.org/".into(), password: Some("another-password".into()), ..Default::default() };
        crate::secrets::fail_next_write();
        assert!(add_dav(&p.config_file, &dav).is_err());
        let bundle = Bundle { version: 1, config: legacy_account(&spec),
            secrets: BTreeMap::new(), tokens: BTreeMap::new(), scoped_contacts: vec![] };
        crate::secrets::fail_next_write();
        assert!(restore_bundle(&p, bundle, true).is_err());
        assert!(!p.config_file.with_extension("toml.bak").exists());
        assert_eq!(std::fs::read_to_string(&p.config_file)?, before);
        Ok(())
    }

    #[test]
    fn backup_preserves_legacy_dav_scope() -> Result<()> {
        for legacy in [true, false] {
            restore_secret("dav", "home", "saved", legacy, &mut Vec::new())?;
            assert_eq!(crate::secrets::lookup_entry("dav", "home")?, Some(("saved".into(), legacy)));
        }
        Ok(())
    }

    #[test]
    fn display_names_do_not_control_cache_identity() -> Result<()> {
        let p = tmp("account-id");
        let mut spec = Spec { name: "Personal".into(), email: "me@example.org".into(),
            display_name: Some("Sender".into()), imap_host: "imap.example.org".into(),
            password_cmd: Some("dummy".into()), ..Default::default() };
        let cfg = add(&p.config_file, &spec)?;
        let key = cfg.account_key("Personal")?;
        assert_eq!(uuid::Uuid::parse_str(key)?.get_version_num(), 4);
        let store = crate::store::Store::open(&p)?;
        let inbox = store.upsert_folder(key, "INBOX", None, Some("inbox"), true)?;
        store.set_state(key, "sync", Some("first"))?;
        let rename = |key: &str| update(&p.config_file, key, &[(vec!["display_name"], Value::Str("Private".into()))]);
        let renamed = rename(key)?;
        assert_eq!(renamed.resolve_search("account:Private"), format!("account:\"{key}\""));
        assert_eq!(renamed.account_key("Private")?, key);
        assert_eq!(renamed.account(key)?.identities[0].name.as_deref(), Some("Sender"));
        assert_eq!(store.folder_named(renamed.account_key("Private")?, "INBOX")?, Some(inbox));
        for field in ["name", "id"] {
            assert!(update(&p.config_file, key, &[(vec![field], Value::Str("change".into()))]).is_err());
        }
        remove_account(&p, key, false)?;
        spec.name = "Private".into();
        let fresh = add(&p.config_file, &spec)?;
        let new_key = fresh.account_key("Private")?;
        assert_ne!(new_key, key);
        assert!(fresh.account(key).is_err());
        assert!(store.folder_named(new_key, "INBOX")?.is_none());
        assert!(store.state(new_key, "sync")?.is_none());
        assert!(store.state(key, "sync")?.is_none());
        assert!(store.folder_named(key, "INBOX")?.is_none());
        let legacy = legacy_account(&spec);
        check_and_write(&p.config_file, &legacy)?;
        let legacy_id = crate::config::account_id("Private").to_string();
        update(&p.config_file, "Private", &[(vec!["display_name"], Value::Str("Home".into()))])?;
        let cfg = Config::load(&p.config_file)?;
        assert_eq!(cfg.account_key(&legacy_id)?, "Private");
        assert_eq!(cfg.account_key("Home")?, "Private");
        update(&p.config_file, "Private", &[(vec!["display_name"], Value::Str("New label".into()))])?;
        let cfg = Config::load(&p.config_file)?;
        assert_eq!(cfg.resolve_search("account:\"New label\""), "account:\"Private\"");
        // Removing a pre-UUID profile must not make its storage key available to a new account.
        store.set_state("Private", "sync", Some("legacy"))?;
        write_private(&p.tokens().join("Private.json"), b"legacy-token")?;
        remove_account(&p, "Private", false)?;
        assert!(store.state("Private", "sync")?.is_none());
        let recreated = add(&p.config_file, &spec)?;
        let key = recreated.account_key("Private")?;
        assert_ne!(key, "Private");
        assert!(store.state(key, "sync")?.is_none());
        assert!(!p.tokens().join(format!("{key}.json")).exists());
        assert!(!p.tokens().join("Private.json").exists());
        Ok(())
    }

    fn legacy_account(spec: &Spec) -> String {
        let text = spec.to_toml().unwrap();
        let mut doc: toml_edit::DocumentMut = text.parse().unwrap();
        let table = doc["account"][0].as_table_mut().unwrap();
        table.remove("id");
        table.remove("display_name");
        table["name"] = toml_edit::value(&spec.name);
        if let Some(password) = &spec.password {
            table["auth"]["password"] = toml_edit::value(password);
        }
        doc.to_string()
    }

    const TEST_TOKEN: &str = r#"{"access_token":"replacement","refresh_token":"test","expires_at":0}"#;

    #[test]
    fn restore_skips_tokens_the_backup_has_no_account_for() {
        let p = tmp("restore-stale-token");
        let spec = Spec { name: "home".into(), email: "a@x.example".into(), imap_host: "h".into(), password: Some("test".into()), ..Default::default() };
        check_and_write(&p.config_file, &legacy_account(&spec)).unwrap();
        let config = std::fs::read_to_string(&p.config_file).unwrap();
        // Legacy exports may include tokens for accounts already removed.
        let bundle = Bundle {
            version: 1,
            config,
            tokens: BTreeMap::from([("home".into(), TEST_TOKEN.into()), ("old".into(), "stale".into()), ("../escape".into(), "x".into())]),
            secrets: BTreeMap::new(),
            scoped_contacts: Vec::new(),
        };
        let (_, warnings) = restore_bundle(&p, bundle, true).unwrap();
        assert_eq!(warnings.iter().filter(|w| w.starts_with("Skipped the sign-in token")).count(), 2, "{warnings:?}");
        assert!(!p.tokens().join("home.json").exists());
        assert_eq!(store_key::read(&p,&Key::primary("home")).unwrap().unwrap().token.bearer(), "replacement");
        assert!(!p.tokens().join("old.json").exists());
        assert!(!p.tokens().join("../escape.json").exists());
        {
            assert!(!std::fs::read_to_string(&p.config_file).unwrap().contains("password ="));
            assert_eq!(crate::secrets::get("password", "home").as_deref(), Some("test"));
        }
    }

    #[test]
    fn restore_validates_the_bundle_before_replacing_live_files() {
        let p = tmp("restore-validation");
        let spec = Spec { name: "home".into(), email: "a@x.example".into(), imap_host: "h".into(), password: Some("test".into()), ..Default::default() };
        check_and_write(&p.config_file, &legacy_account(&spec)).unwrap();
        let original = std::fs::read_to_string(&p.config_file).unwrap();
        write_private(&p.tokens().join("home.json"), b"existing").unwrap();
        let bundle = || Bundle {
            version: 1,
            config: format!("# restored\n{original}"),
            tokens: BTreeMap::from([("home".into(), TEST_TOKEN.into())]),
            secrets: BTreeMap::new(),
            scoped_contacts: Vec::new(),
        };
        let mut invalid = bundle();
        invalid.version = 3;
        assert!(restore_bundle(&p, invalid, true).is_err());
        let mut invalid = bundle();
        invalid.config = "account = 'invalid'".into();
        assert!(restore_bundle(&p, invalid, true).is_err());
        let mut foreign = bundle();
        foreign.config = r#"[[account]]
name="home"
identity=[{address="me@example.org"}]
auth={method="oauth2",provider="google",client_id="example"}
imap={host="foreign.example.org",user="me"}
"#.into();
        let error = restore_bundle(&p, foreign, true).err().unwrap();
        assert!(format!("{error:#}").contains("foreign.example.org"), "{error:#}");
        assert_eq!(std::fs::read_to_string(&p.config_file).unwrap(), original);
        assert_eq!(std::fs::read(p.tokens().join("home.json")).unwrap(), b"existing");
        let mut unsafe_backup = bundle();
        unsafe_backup.config = original.replace("home", "older/account");
        let error = restore_bundle(&p, unsafe_backup, true).err().unwrap();
        assert!(error.to_string().contains("unsafe account key"));
        assert_eq!(std::fs::read_to_string(&p.config_file).unwrap(), original);
        assert_eq!(std::fs::read(p.tokens().join("home.json")).unwrap(), b"existing");
        let mut ambiguous = bundle();
        ambiguous.config += &legacy_account(&Spec { name: "home.graph-s".into(), ..spec });
        ambiguous.tokens.insert("home.graph-s".into(), String::new());
        assert!(restore_bundle(&p, ambiguous, true).is_err());
        let mut blocked = bundle();
        blocked.tokens.insert("home.graph-s".into(), TEST_TOKEN.into());
        let destination = Key::primary("home").graph("s").unwrap().name();
        let foreign = Entry::fresh(&Key::primary("other"), serde_json::from_str(TEST_TOKEN).unwrap());
        let data = serde_json::to_string(&foreign).unwrap();
        #[cfg(unix)]
        crate::secrets::set(store_key::KIND, &destination, &data).unwrap();
        #[cfg(windows)]
        write_private(&p.credentials().join(format!("{destination}.json")), &crate::oauth::encode_token(data.as_bytes()).unwrap()).unwrap();
        let error = restore_bundle(&p, blocked, true).err().unwrap();
        assert!(error.to_string().contains("another account or purpose"));
        assert!(store_key::read(&p, &Key::primary("home")).unwrap().is_none());
        assert_eq!(std::fs::read_to_string(&p.config_file).unwrap(), original);
        assert_eq!(std::fs::read(p.tokens().join("home.json")).unwrap(), b"existing");
    }

    #[test]
    fn export_import_roundtrip() {
        let p = tmp("export");
        // Use a long sentinel to avoid accidental matches in ciphertext.
        let secret = "plaintext-password-must-not-appear-0f3a9c";
        let s = Spec { name: "a".into(), email: "a@x.example".into(), imap_host: "h".into(), password: Some(secret.into()), ..Default::default() };
        let key = add(&p.config_file, &s).unwrap().accounts[0].name.clone();
        write_private(&p.tokens().join(format!("{key}.json")), crate::oauth::encode_token(TEST_TOKEN.as_bytes()).unwrap().as_ref()).unwrap();
        let file = p.data_dir.join("bundle.age");
        assert_eq!(export(&p, &file, "correct horse").unwrap(), 2);
        assert!(!std::fs::read(&file).unwrap().windows(secret.len()).any(|w| w == secret.as_bytes()), "encrypted");

        let q = tmp("import");
        assert!(import(&q, &file, "wrong", false).is_err());
        let (cfg, _) = import(&q, &file, "correct horse", false).unwrap();
        assert_eq!(cfg.accounts[0].name, key);
        assert_eq!(cfg.accounts[0].label(), "a");
        assert!(!q.tokens().join(format!("{key}.json")).exists());
        assert_eq!(store_key::read(&q,&Key::primary(&key)).unwrap().unwrap().token.bearer(), "replacement");
        assert!(import(&q, &file, "correct horse", false).is_err(), "no silent overwrite");
        #[cfg(unix)]
        {
            let target = q.config_file.with_file_name("dotfiles.toml");
            std::fs::rename(&q.config_file, &target).unwrap();
            std::os::unix::fs::symlink(&target, &q.config_file).unwrap();
            add_search(&q.config_file, "after backup", "is:unread").unwrap();
        }
        import(&q, &file, "correct horse", true).unwrap();
        #[cfg(unix)]
        {
            assert!(q.config_file.is_symlink());
            assert!(Config::load(&q.config_file).unwrap().searches.is_empty());
        }
        assert!(q.config_file.with_extension("toml.bak").exists());
    }

    #[test]
    fn saved_searches() {
        let dir = std::env::temp_dir().join(format!("thurn-ss-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("config.toml");
        std::fs::write(&f, "# mine\n[[account]]\nname = \"a\"\n[[account.identity]]\naddress = \"me@a.example\"\n[account.imap]\nhost = \"h\"\nuser = \"u\"\n[account.auth]\nmethod = \"password\"\npassword = \"x\"\n").unwrap();
        let c = add_search(&f, "Boss, unread", "from:boss is:unread").unwrap();
        assert_eq!(c.searches.len(), 1);
        let c = add_search(&f, "Boss, unread", "from:boss is:unread newer:7d").unwrap();
        assert_eq!((c.searches.len(), c.searches[0].query.as_str()), (1, "from:boss is:unread newer:7d"), "same name: replaced");
        assert!(std::fs::read_to_string(&f).unwrap().starts_with("# mine"), "comments kept");
        assert!(remove_search(&f, "Boss, unread").unwrap().searches.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn general_settings() {
        let dir = std::env::temp_dir().join(format!("thurn-gen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("config.toml");
        std::fs::write(&f, "[[account]]\nname = \"a\"\n[[account.identity]]\naddress = \"me@a.example\"\n[account.imap]\nhost = \"h\"\nuser = \"u\"\n[account.auth]\nmethod = \"password\"\npassword = \"x\"\n").unwrap();
        assert_eq!(Config::load(&f).unwrap().view.default, crate::config::DefaultView::Clean, "Clean unless chosen");
        let c = update(&f, "", &[(vec!["view", "default"], Value::Str("original".into()))]).unwrap();
        assert_eq!(c.view.default, crate::config::DefaultView::Original);
        assert_eq!(c.view.mark_read_delay(), std::time::Duration::from_secs(1));
        let key = vec!["view", "mark_read_seconds"];
        for seconds in [3, 0] {
            let c = update(&f, "", &[(key.clone(), Value::Int(seconds))]).unwrap();
            assert_eq!(c.view.mark_read_delay().as_secs(), seconds as u64);
        }
        assert!(update(&f, "", &[(key.clone(), Value::Int(-1))]).is_err());
        let c = update(&f, "", &[(key, Value::Remove)]).unwrap();
        assert_eq!(c.view.mark_read_seconds, 1);
        assert_eq!(get(&f, "", &["view", "default"]).as_deref(), Some("original"));
        let c = update(
            &f,
            "",
            &[
                (vec!["view", "list_scroll_lines"], Value::Float(3.0)),
                (vec!["view", "message_scroll_lines"], Value::Float(0.5)),
                (vec!["view", "smooth_scrolling"], Value::Bool(false)),
            ],
        )
        .unwrap();
        assert_eq!((c.view.list_scroll_lines, c.view.message_scroll_lines, c.view.smooth_scrolling), (Some(3.0), Some(0.5), false));
        // Accept integer literals in hand-edited configurations.
        let text = std::fs::read_to_string(&f).unwrap().replace("list_scroll_lines = 3.0", "list_scroll_lines = 3");
        std::fs::write(&f, text).unwrap();
        assert_eq!(Config::load(&f).unwrap().view.list_scroll_lines, Some(3.0));
        let _ = std::fs::remove_dir_all(dir);
    }
}
