pub(crate) mod edit;
pub(crate) mod endpoints;
pub(crate) mod graph_endpoint;
pub mod protection;
mod account;
pub use account::*;
mod provider;
mod prefs;
pub use prefs::*;
mod units;
pub use units::*;
mod validate;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Deserializer};
use std::time::Duration;

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default, rename = "account")]
    pub accounts: Vec<Account>,
    #[serde(default, rename = "local")]
    pub local: Vec<LocalMailbox>,
    /// OpenPGP keyserver for manual lookups.
    /// Default: hkps://keys.openpgp.org
    pub keyserver: Option<String>,
    /// Optional local spam and virus filters.
    #[serde(default)]
    pub filters: Filters,
    #[serde(default)]
    pub compose: ComposePrefs,
    #[serde(default)]
    pub view: ViewPrefs,
    /// Color labels stored as IMAP or JMAP keywords.
    /// Defaults to Thunderbird's five labels ($label1 through $label5).
    #[serde(default, rename = "tag")]
    pub tags: Vec<Tag>,
    /// Saved searches, each with a name and query.
    #[serde(default, rename = "search")]
    pub searches: Vec<SavedSearch>,
    /// Also retain folders with no saved searches.
    #[serde(default)]
    pub search_folders: Vec<String>,
    #[serde(default)]
    pub calendar: CalendarPrefs,
    /// Calendars subscribed to by URL (read only), e.g. holidays.
    #[serde(default, rename = "subscription")]
    pub subscriptions: Vec<Subscription>,
    /// Standalone CardDAV and CalDAV accounts.
    #[serde(default, rename = "dav")]
    pub dav: Vec<DavAccount>,
    /// Signatures, chosen per identity (`use_signature`).
    #[serde(default, rename = "signature")]
    pub signatures: Vec<Signature>,
    /// Mail rules for new mail in your inboxes, in order.
    #[serde(default, rename = "rule")]
    pub rules: Vec<Rule>,
    #[serde(default)]
    pub logging: LogPrefs,
    #[serde(default)]
    pub security: SecurityPrefs,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LocalMailbox {
    /// Immutable storage key. Old profiles retain their original name as a
    /// storage alias so their Maildir, tokens and sync state stay in place.
    #[serde(alias = "id")]
    pub name: String,
    pub display_name: Option<String>,
    pub path: std::path::PathBuf,
}

/// `[[subscription]]`: an iCalendar feed (webcal:// or https://), read only.
#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Subscription {
    pub name: String,
    pub url: String,
    /// "#rrggbb"
    pub color: Option<String>,
    /// Feed refresh interval, such as "1h" (default) or "1d".
    pub refresh: Option<String>,
}

/// `[[rule]]`: what happens to new mail arriving in an inbox that matches
/// a search (`when`, thurn's search language). Actions: mark read, flag,
/// tag, then move or trash. Rules never send mail.
#[derive(Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub name: String,
    /// e.g. `from:github.com subject:"[thurn]"`
    pub when: String,
    /// Only this account's inbox (default: every account).
    pub account: Option<String>,
    /// Enabled unless explicitly disabled.
    pub enabled: Option<bool>,
    /// A folder (its name, or its last part) in the message's account.
    #[serde(rename = "move")]
    pub move_to: Option<String>,
    #[serde(default)]
    pub mark_read: bool,
    #[serde(default)]
    pub flag: bool,
    /// A tag's name (or a keyword).
    pub tag: Option<String>,
    #[serde(default)]
    pub trash: bool,
    /// Stop processing further rules for this message.
    #[serde(default)]
    pub stop: bool,
}

impl Rule {
    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// Format the rule actions for display.
    pub fn actions(&self) -> String {
        let mut a = vec![];
        if self.mark_read {
            a.push("mark read".to_string());
        }
        if self.flag {
            a.push("flag".into());
        }
        if let Some(t) = self.tag.as_ref().filter(|t| !t.is_empty()) {
            a.push(format!("tag {t}"));
        }
        if let Some(m) = self.move_to.as_ref().filter(|m| !m.is_empty()) {
            a.push(format!("move to {m}"));
        }
        if self.trash {
            a.push("trash".into());
        }
        if self.stop {
            a.push("stop".into());
        }
        if a.is_empty() { "nothing".into() } else { a.join(", ") }
    }
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Signature {
    pub name: String,
    /// The plain text (also used in plain-text messages).
    #[serde(default)]
    pub text: String,
    /// Optional HTML signature for rich-text messages.
    pub html: Option<String>,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Tag {
    pub name: String,
    /// #rrggbb
    pub color: String,
    /// The keyword on the server (default: the name, lowercased, no spaces).
    pub keyword: Option<String>,
}

impl Tag {
    pub fn keyword(&self) -> String {
        self.keyword.clone().unwrap_or_else(|| self.name.to_lowercase().split_whitespace().collect::<Vec<_>>().join("_"))
    }
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SavedSearch {
    pub name: String,
    pub folder: Option<String>,
    pub query: String,
}

/// Thunderbird's tags (the same keywords, so tags set there show here).
fn default_tags() -> Vec<Tag> {
    [("Important", "#ff2600", "$label1"), ("Work", "#ff9900", "$label2"), ("Personal", "#009900", "$label3"), ("To Do", "#3333ff", "$label4"), ("Later", "#993399", "$label5")]
        .iter()
        .map(|(n, c, k)| Tag { name: n.to_string(), color: c.to_string(), keyword: Some(k.to_string()) })
        .collect()
}

/// Internal owner of calendars and address books stored only on this device.
/// It must never be used as a sync account or a credential key.
pub const LOCAL_PIM: &str = "#local-pim";

/// New storage keys are random UUIDs. Give legacy keys a stable UUID without
/// renaming files or moving credentials. Display labels never enter this mapping.
pub fn account_id(key: &str) -> uuid::Uuid {
    uuid::Uuid::try_parse(key).ok().filter(|id| id.to_string() == key)
        .unwrap_or_else(|| uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, format!("thurn:account:{key}").as_bytes()))
}

impl Config {
    fn account_labels(&self) -> impl Iterator<Item = (&str, &str)> {
        self.accounts.iter().map(|a| (a.name.as_str(), a.label()))
            .chain(self.dav.iter().map(|d| (d.name.as_str(), d.display_name.as_deref().unwrap_or(&d.name))))
            .chain(self.local.iter().map(|l| (l.name.as_str(), l.display_name.as_deref().unwrap_or(&l.name))))
    }

    pub fn account_label<'a>(&'a self, key: &'a str) -> &'a str {
        if key == LOCAL_PIM { return "On this computer"; }
        self.account_labels().find(|(k, _)| *k == key).map_or(key, |(_, label)| label)
    }

    /// Resolve a user selection only at the UI/CLI boundary. Stored references
    /// must always use exact keys, including references to removed accounts.
    pub fn account_key<'a>(&'a self, input: &str) -> Result<&'a str> {
        let id = uuid::Uuid::try_parse(input).ok().filter(|id| id.to_string() == input);
        self.account_labels().find(|(key, label)| *label == input || *key == input
            || id.is_some_and(|id| account_id(key) == id)).map(|(key, _)| key)
            .with_context(|| format!("no account named {input:?}"))
    }
}

impl Config {
    /// The tags in use (configured, or the defaults).
    pub fn tags(&self) -> Vec<Tag> {
        if self.tags.is_empty() { default_tags() } else { self.tags.clone() }
    }

    /// Resolve user-entered filters before handing a query to SQLite.
    pub fn resolve_search(&self, query: &str) -> String {
        self.resolve_search_with(query, |_| None)
    }

    fn resolve_search_with<'a>(&'a self, query: &str, renamed: impl Fn(&str) -> Option<&'a str>) -> String {
        let tags = self.tags();
        crate::search::tokens(query).into_iter().map(|word| {
            if let Some((kind, value)) = word.split_once(':') {
                let name = value.trim_matches('"');
                if kind.eq_ignore_ascii_case("account") {
                    if let Some(key) = renamed(name).or_else(|| self.account_key(name).ok()) {
                        return format!("account:\"{key}\"");
                    }
                } else if kind.eq_ignore_ascii_case("tag")
                    && let Some(t) = tags.iter().find(|t| t.name.eq_ignore_ascii_case(name) || t.name.replace(' ', "").eq_ignore_ascii_case(name))
                {
                    return format!("tag:{}", t.keyword());
                }
            }
            word
        }).collect::<Vec<_>>().join(" ")
    }
}

/// Account colors when none is set (Thunderbird-like, readable on light and dark).
const ACCOUNT_COLORS: [&str; 8] = ["#0a84ff", "#ff9400", "#2ac3a2", "#9059ff", "#e22850", "#d7b600", "#00b3f4", "#ff6bba"];

impl Config {
    /// Use the configured color or select a palette color by account position.
    pub fn account_color(&self, name: &str) -> String {
        let i = self.accounts.iter().position(|a| a.name == name).unwrap_or(0);
        self.accounts
            .get(i)
            .and_then(|a| a.color.clone())
            .filter(|c| c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|x| x.is_ascii_hexdigit()))
            .unwrap_or_else(|| ACCOUNT_COLORS[i % ACCOUNT_COLORS.len()].to_string())
    }

    pub fn keyserver(&self) -> &str {
        self.keyserver.as_deref().unwrap_or(protection::DEFAULT_KEYSERVER)
    }
}

pub const EXAMPLE: &str = include_str!("config/example.toml");

#[test]
fn parses_example_account() -> Result<()> {
    let text = EXAMPLE.lines().filter_map(|line| line.strip_prefix("# "))
        .filter(|line| !line.starts_with('#') && (line.starts_with('[') || line.contains(" = ")))
        .collect::<Vec<_>>().join("\n");
    let cfg: Config = toml::from_str(&text)?;
    Config::validate_structure(&cfg)?;
    assert_eq!(cfg.account("home")?.imap.as_ref().unwrap().host, "imap.example.com");
    assert!(cfg.account("work")?.is_microsoft());
    Ok(())
}

impl Config {
    pub fn load(path: &std::path::Path) -> Result<Self> {
        let cfg = Self::load_for_setup(path)?;
        if cfg.accounts.is_empty() && cfg.dav.is_empty() && cfg.local.is_empty() {
            bail!("no accounts configured in {} — add one with `thurn-cli account add`", path.display());
        }
        Ok(cfg)
    }

    pub fn load_for_setup(path: &std::path::Path) -> Result<Self> {
        if !path.exists() {
            let dir = path.parent().context("Missing configuration directory")?;
            crate::platform::permissions::private_dir().recursive(true).create(dir)?;
            match crate::platform::filesystem::publish_new(dir, path, edit::initial_config().as_bytes()) {
                Ok(()) => {},
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        Self::existing(path)
    }

    pub fn existing(path: &std::path::Path) -> Result<Self> {
        Self::read(path)?.with_context(|| format!("Missing configuration {}", path.display()))
    }

    /// A mail account's calendars or contacts without a server address are off, unless the
    /// account's provider supplies the server. Thurn never looks for one.
    pub(crate) fn switch_off_unaddressed_dav(&mut self) {
        for a in &mut self.accounts {
            let provider = a.provider_dav();
            for d in [&mut a.dav, &mut a.cal].into_iter().flatten() {
                if d.url.as_deref().is_none_or(|u| u.trim().is_empty()) && !d.jmap && !provider {
                    d.enabled = Some(false);
                }
            }
        }
    }

    /// Read an existing profile without creating files or directories.
    pub fn read(path: &std::path::Path) -> Result<Option<Self>> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut cfg: Config = toml::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
        cfg.switch_off_unaddressed_dav();
        if cfg.readable_secrets(crate::platform::permissions::mode(&std::fs::metadata(path)?)) {
            let path = path.to_string_lossy();
            let path = crate::terminal_text(&path, false);
            eprintln!("warning: {path} contains credentials accessible to other users. Set its permissions to 600.");
            log::warn!("The configuration file contains credentials and has group or other permissions");
        }
        // Keep offline mail and Settings available for older profiles. Each
        // transport also validates its destination before connecting.
        Self::validate_structure(&cfg)?;
        Ok(Some(cfg))
    }

    /// An identity's signature: (plain text, formatted HTML if any).
    pub fn signature_for(&self, id: &Identity) -> Option<(String, Option<String>)> {
        let (text, html) = match &id.use_signature {
            Some(n) => {
                let s = self.signatures.iter().find(|s| &s.name == n)?;
                (s.text.clone(), s.html.clone())
            }
            None => (id.signature.clone()?, id.signature_html.clone()),
        };
        (!text.trim().is_empty()).then_some((text, html))
    }

    /// Resolve a collection owner without making local collections sync accounts.
    pub fn pim_account(&self, name: &str) -> Result<Account> {
        if let Ok(a) = self.account(name) {
            return Ok(a.clone());
        }
        let d = self.dav.iter().find(|d| d.name == name);
        anyhow::ensure!(name == LOCAL_PIM || d.is_some(), "no account named {name:?}");
        Ok(Account::pim_owner(name, self.account_label(name), d))
    }

    fn readable_secrets(&self, mode: u32) -> bool {
        mode & 0o077 != 0 && !self.plain_passwords().is_empty()
    }

    /// List credentials stored unencrypted in config.toml, identified by account and service.
    pub fn plain_passwords(&self) -> Vec<String> {
        let mut out = vec![];
        for a in &self.accounts {
            match &a.auth {
                Auth::Password { password: Some(_), .. } => out.push(format!("{}: password", a.name)),
                Auth::Oauth2 { client_secret, password, .. } => {
                    if client_secret.is_some() { out.push(format!("{}: OAuth client secret", a.name)); }
                    if password.is_some() { out.push(format!("{}: password", a.name)); }
                }
                Auth::Token { token: Some(_), .. } => out.push(format!("{}: API token", a.name)),
                _ => {}
            }
            if a.dav.as_ref().is_some_and(|d| d.password.is_some()) {
                out.push(format!("{}: contacts password", a.name));
            }
            if a.cal.as_ref().is_some_and(|d| d.password.is_some()) {
                out.push(format!("{}: calendars password", a.name));
            }
        }
        for d in self.dav.iter().filter(|d| d.password.is_some()) {
            out.push(format!("{}: password", d.name));
        }
        out
    }

    pub fn mailbox_names(&self) -> impl Iterator<Item = &str> {
        self.mail_accounts().map(|a| a.name.as_str()).chain(self.local.iter().map(|l| l.name.as_str()))
    }

    pub fn mail_accounts(&self) -> impl Iterator<Item = &Account> {
        self.accounts.iter().filter(|a| a.mail_enabled)
    }

    pub fn account(&self, name: &str) -> Result<&Account> {
        self.accounts
            .iter()
            .find(|a| a.name == name)
            .with_context(|| format!("no account named {name:?}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamav_is_opt_in_and_only_daemon_modes_scan_downloads() {
        let defaults: Filters = toml::from_str("").unwrap();
        assert_eq!(defaults.virus, ClamMode::Off);
        assert_eq!(defaults.batch_size(), 200);
        for mode in ["auto", "daemon", "console", "off"] {
            let cfg: Filters = toml::from_str(&format!("virus='{mode}'\nautoscan=true\nbatch_messages=4")).unwrap();
            assert_eq!(cfg.scan_incoming(), matches!(mode, "auto" | "daemon"));
            assert_eq!(cfg.batch_size(), 4);
        }
        let old: Filters = toml::from_str("virus='auto'\nautoscan='all'\nbatch_mib=0").unwrap();
        assert!(!old.scan_incoming());
        assert_eq!(old.batch_size(), 1);
        assert!(toml::from_str::<Filters>("batch_messages=0").is_err());
    }

    #[test]
    fn only_loopback_mail_servers_can_use_plain() {
        for host in ["localhost", "LOCALHOST", "127.0.0.1", "127.1.2.3", "::1", "[::1]"] {
            let pinned = Security::Plain.connect_host(host, "IMAP").unwrap();
            assert!(pinned.parse::<std::net::IpAddr>().unwrap().is_loopback());
        }
        for host in ["mail.example.org", "localhost.example.org", "127.0.0.1.example.org", "10.0.0.1", "::", "0.0.0.0"] {
            assert!(Security::Plain.connect_host(host, "SMTP").is_err());
            for secure in [Security::Tls, Security::Starttls] {
                assert_eq!(secure.connect_host(host, "SMTP").unwrap(), host);
            }
        }
    }

    #[test]
    fn insecure_settings_cannot_be_saved_but_old_profiles_can_be_opened() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let mail = "[[account]]\nname='a'\n[[account.identity]]\naddress='me@example.org'\n[account.auth]\nmethod='password'\n";
        let imap = format!("{mail}[account.imap]\nhost='mail.example.org'\nuser='me'\n");
        for text in [
            format!("{imap}security='plain'"),
            format!("{imap}[account.smtp]\nhost='smtp.example.org'\nsecurity='plain'"),
            format!("{mail}[account.jmap]\nurl='http://jmap.example.org'\nuser='me'"),
            format!("{imap}[account.cal]\nurl='http://calendar.example.org'"),
            format!("{imap}[account.dav]\nallowed_origins=['http://contacts.example.org']"),
            "[[dav]]\nname='a'\nkind='carddav'\nurl='http://book.example.org'\nuser='me'".into(),
            "[[subscription]]\nname='a'\nurl='http://feed.example.org'".into(),
        ] {
            std::fs::write(&path, &text)?;
            let cfg = Config::load_for_setup(&path)?;
            assert!(Config::validate(&cfg).is_err(), "{text}");
            let secure = text.replace("http://", "https://").replace("'plain'", "'starttls'");
            Config::validate(&toml::from_str(&secure)?)?;
        }
        Ok(())
    }

    #[test]
    fn calendars_and_contacts_need_a_server_address() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let account = |name: &str, host: &str, auth: &str, services: &str| format!(
            "[[account]]\nname='{name}'\n[[account.identity]]\naddress='me@{name}.example'\n[account.imap]\nhost='{host}'\nuser='me'\n[account.auth]\n{auth}\n{services}\n");
        let password = "method='password'\npassword='p'";
        let text = [
            account("generic", "mail.example.org", password, "[account.cal]\nmail_accounts=['generic']\n[account.dav]\nurl='https://dav.example.org/'"),
            account("blank", "mail.example.org", password, "[account.cal]\nurl=' '\n[account.dav]\nenabled=true"),
            account("fastmail", "imap.fastmail.com", password, "[account.cal]\n[account.dav]"),
        ].concat();
        std::fs::write(&path, &text)?;
        let cfg = Config::read(&path)?.unwrap();
        let on = |name: &str| {
            let a = cfg.account(name).unwrap();
            [&a.cal, &a.dav].map(|d| d.as_ref().is_some_and(|d| d.enabled != Some(false)))
        };
        assert_eq!(on("generic"), [false, true], "no calendar address: calendars are off");
        assert_eq!(on("blank"), [false, false]);
        assert_eq!(on("fastmail"), [true, true], "the provider supplies its servers");
        assert!(crate::calendar::accounts(&cfg).iter().all(|a| a.name != "generic" && a.name != "blank"));
        // A connection never derives a server from the address.
        let mut generic = cfg.account("generic")?.clone();
        generic.cal.as_mut().unwrap().enabled = None;
        let paths = crate::Paths { config_file: path.clone(), data_dir: dir.path().join("data") };
        let err = crate::send::block_on(crate::dav_client::client(&generic, &paths, thurn_dav::Kind::Calendars)).err().unwrap().to_string();
        assert!(err.contains("enter the CalDAV server address") && !err.contains("generic.example"), "{err}");
        Ok(())
    }

    #[test]
    fn rejects_rule_without_effective_condition() {
        let cfg: Config = toml::from_str("[[rule]]\nname = 'empty'\nwhen = 'from: subject:'\ntrash = true").unwrap();
        assert!(Config::validate(&cfg).is_err());
    }

    #[test]
    fn standalone_calendars_follow_their_mail_account() {
        let text = r#"
            [[account]]
            name = "w"
            [[account.identity]]
            address = "me@x.com"
            [[account.identity]]
            address = "*@x.org"
            [account.imap]
            host = "imap.x.com"
            user = "me@x.com"
            [account.auth]
            method = "password"
            password = "p"
            [[account]]
            name = "h"
            [[account.identity]]
            address = "me@y.com"
            [account.imap]
            host = "imap.y.com"
            user = "me@y.com"
            [account.auth]
            method = "password"
            password = "p"
            [[dav]]
            name = "same-user"
            kind = "caldav"
            url = "https://dav.x.com/"
            user = "ME@x.com"
            [[dav]]
            name = "wildcard"
            kind = "caldav"
            url = "https://dav.x.org/"
            user = "a@x.org"
            [[dav]]
            name = "named"
            kind = "caldav"
            url = "https://dav.z.com/"
            user = "me@x.com"
            mail_accounts = ["h"]
            [[dav]]
            name = "contacts"
            kind = "carddav"
            url = "https://dav.x.com/"
            user = "me@x.com"
        "#;
        let mut cfg: Config = toml::from_str(text).unwrap();
        Config::validate(&cfg).unwrap();
        assert!(cfg.calendar_usable_for("w", "w"));
        assert!(!cfg.calendar_usable_for("w", "h"));
        cfg.accounts[1].cal = Some(Dav { mail_accounts: vec!["w".into()], ..Default::default() });
        assert!(cfg.calendar_usable_for("w", "h"));
        assert!(cfg.calendar_usable_for("h", "h"));
        assert!(!cfg.calendar_usable_for("h", "w"));
        Config::validate(&cfg).unwrap();
        assert!(cfg.calendar_usable_for("w", "same-user"));
        assert!(!cfg.calendar_usable_for("h", "same-user"));
        assert!(!cfg.calendar_usable_for("w", "wildcard"), "a wildcard identity can't establish ownership");
        assert!(cfg.calendar_usable_for("h", "named"));
        assert!(!cfg.calendar_usable_for("w", "named"), "an explicit list replaces the address match");
        assert!(!cfg.calendar_usable_for("w", "contacts"));
        let bad: Config = toml::from_str(&text.replace(r#"["h"]"#, r#"["nobody"]"#)).unwrap();
        assert!(Config::validate(&bad).is_err());
    }

    #[test]
    fn parses_policy_values() {
        assert_eq!(parse_window("all").unwrap(), Window::All);
        assert_eq!(parse_window("2w").unwrap(), Window::Days(14));
        assert_eq!(parse_window("1y").unwrap(), Window::Days(365));
        assert_eq!(parse_size("25M").unwrap(), 25 << 20);
        assert_eq!(parse_size("512kb").unwrap(), 512 << 10);
        assert_eq!(parse_duration("5m").unwrap(), Duration::from_secs(300));
        assert_eq!(parse_attachments("none").unwrap(), Attachments::UpTo(0));
        assert_eq!(parse_attachments("1M").unwrap(), Attachments::UpTo(1 << 20));
        assert_eq!(parse_attachments("ALL").unwrap(), Attachments::All);
    }

    #[test]
    fn parses_example_account() {
        let cfg: Config = toml::from_str(
            r#"
            [[account]]
            name = "w"
            [[account.identity]]
            address = "me@x.com"
            name = "Me"
            [[account.identity]]
            address = "*@me.anonaddy.me"
            [account.imap]
            host = "outlook.office365.com"
            user = "me@x.com"
            [account.auth]
            method = "oauth2"
            provider = "microsoft"
            client_id = "abc"
            [account.sync]
            bodies = "90d"
            "#,
        )
        .unwrap();
        let a = &cfg.accounts[0];
        assert!(a.validate_keyword("$label1").is_ok());
        assert!(a.validate_keyword("Büro").is_err());
        assert!(a.validate_keyword("a b").is_err());
        assert_eq!(a.imap.as_ref().unwrap().port(), 993);
        assert_eq!(a.sync.bodies, Window::Days(90));
        assert_eq!(a.sync.headers, Window::All);
        assert!(matches!(a.auth, Auth::Oauth2 { provider: Provider::Microsoft, .. }));

        // Preserve the original alias when selecting a reply identity.
        for (addresses, name, email) in [
            (vec!["bob@y.com", "ME@x.com"], Some("Me"), "ME@x.com"),
            (vec!["shop-42@me.anonaddy.me"], None, "shop-42@me.anonaddy.me"),
            (vec!["bob@y.com"], Some("Me"), "me@x.com"),
        ] {
            let delivered = addresses.into_iter().map(String::from).collect::<Vec<_>>();
            let (_, from) = crate::compose::choose_identity(&cfg, &a.name, &delivered).unwrap();
            assert_eq!((from.name.as_deref(), from.email.as_str()), (name, email));
        }
        assert!(a.is_me("x@me.anonaddy.me") && !a.is_me("x@anonaddy.me") && !a.is_me("me@x.com.evil"));
    }
}

#[cfg(unix)]
#[test]
fn insecure_mode_warning_covers_client_secret_and_dav() {
    for text in [
        r#"[[account]]
name="demo"
identity=[{address="demo@example.org"}]
auth={method="oauth2", provider="google", client_secret="fixture"}"#,
        r#"[[account]]
name="demo"
identity=[{address="demo@example.org"}]
auth={method="password"}
dav={password="fixture"}"#,
        r#"[[dav]]
name="demo"
kind="caldav"
url="https://test.invalid"
user="demo"
password="fixture""#,
    ] {
        let cfg: Config = toml::from_str(text).unwrap();
        assert!(cfg.readable_secrets(0o644));
        assert!(!cfg.readable_secrets(0o600));
    }
}

#[derive(serde::Deserialize)]
pub(crate) struct BootstrapAccount {
    #[serde(alias = "id")]
    pub(crate) name: String,
    pub(crate) mail_dir: Option<String>,
    pub(crate) maildir_name: Option<String>,
    #[serde(default)]
    pub(crate) mail_archived: bool,
}
// A malformed section must not hide unrelated settings. A missing
// section is empty, but an invalid archive list must block destructive work.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum Section<T> { Valid(T), Invalid(serde::de::IgnoredAny) }

impl<T: Default> Default for Section<T> {
    fn default() -> Self { Self::Valid(T::default()) }
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
pub(crate) struct Bootstrap {
    logging: Section<LogPrefs>,
    account: Section<Vec<BootstrapAccount>>,
    local: Section<Vec<LocalMailbox>>,
}

impl Bootstrap {
    pub(crate) fn read(path: &std::path::Path) -> Result<Self> {
        Ok(toml::from_str(&std::fs::read_to_string(path)?)?)
    }

    pub(crate) fn logging(&self) -> LogPrefs {
        match &self.logging { Section::Valid(p) => p.clone(), _ => LogPrefs::default() }
    }

    pub(crate) fn account_names(self) -> Vec<String> {
        match self.account { Section::Valid(a) => a.into_iter().map(|a| a.name).collect(), _ => vec![] }
    }

    pub(crate) fn locations(self) -> Result<(Vec<BootstrapAccount>, Vec<LocalMailbox>)> {
        let Section::Valid(accounts) = self.account else { bail!("Invalid account mail locations") };
        let Section::Valid(local) = self.local else { bail!("Invalid local archive locations") };
        Ok((accounts, local))
    }
}

#[test]
fn bootstrap_tolerates_invalid_accounts() -> Result<()> {
    for account in ["name='old'", "name=2"] {
        let cfg: Bootstrap = toml::from_str(&format!("[logging]\nlevel='warn'\n[[account]]\n{account}"))?;
        assert_eq!(cfg.logging().level.as_deref(), Some("warn"));
    }
    Ok(())
}

#[test]
fn bootstrap_sections_fail_independently() -> Result<()> {
    let text = "[logging]\nunexpected=true\n[[account]]\nid='a'\nmail_dir='/custom'";
    let cfg: Bootstrap = toml::from_str(text)?;
    assert_eq!(cfg.locations()?.0[0].mail_dir.as_deref(), Some("/custom"));
    assert_eq!(toml::from_str::<Bootstrap>(text)?.logging(), LogPrefs::default());
    let text = "[logging]\nlevel='warn'\n[[local]]\nname=42";
    assert_eq!(toml::from_str::<Bootstrap>(text)?.logging().level.as_deref(), Some("warn"));
    assert!(toml::from_str::<Bootstrap>(text)?.locations().is_err());
    Ok(())
}

#[test]
fn only_setup_creates_config() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("private/config.toml");
    assert!(Config::read(&path)?.is_none());
    assert!(Config::existing(&path).is_err());
    assert!(!path.parent().unwrap().exists());
    Config::load_for_setup(&path)?;
    assert!(Config::read(&path)?.is_some());
    assert_eq!(parse_window("1mo")?, parse_window("1m")?);
    assert_eq!(parse_duration("1m")?.as_secs(), 60);
    Ok(())
}
