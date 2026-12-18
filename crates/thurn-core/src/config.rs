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

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SecurityPrefs {
    /// Warn at startup when config.toml contains unencrypted passwords. Enabled by
    /// default.
    pub warn_plain_passwords: Option<bool>,
}

impl SecurityPrefs {
    pub fn warn_plain_passwords(&self) -> bool {
        self.warn_plain_passwords != Some(false)
    }
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LogPrefs {
    /// error, warn, info (default), debug or trace. `THURN_LOG` overrides it.
    /// Debug includes library diagnostics. Trace adds Thurn detail only. IMAP wire logs stay off.
    pub level: Option<String>,
    /// Redact addresses, names, and quoted text in logs. Enabled by default.
    pub redact: Option<bool>,
}

impl LogPrefs {
    pub fn redact(&self) -> bool {
        self.redact != Some(false)
    }
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CalendarPrefs {
    /// Enable the display time zone selector. The default display and initial event time
    /// zone are local. Events always have a separate time zone setting.
    #[serde(default)]
    pub timezone_support: bool,
    /// "monday" (default) or "sunday".
    pub week_start: Option<String>,
    /// Times as "24h" (14:30, the default) or "12h" (2:30 PM).
    pub time_format: Option<String>,
    /// First and last working hours, such as 8 and 18. The calendar shades time outside
    /// this interval.
    pub day_start: Option<u32>,
    pub day_end: Option<u32>,
    /// Default calendar name for new events.
    pub default_calendar: Option<String>,
    /// Default event duration in minutes (60).
    pub default_minutes: Option<i64>,
    /// Default reminder lead time in minutes. Unset disables the reminder.
    pub default_alert: Option<i64>,
    /// Alerts as desktop notifications (default on).
    pub reminders: Option<bool>,
    /// Local reminder lead time for timed events without an alert. Unset disables this
    /// notification. The event itself is unchanged.
    pub notify_minutes: Option<i64>,
    /// Calendar sync interval in minutes (default 15).
    pub sync_minutes: Option<u64>,
    /// Automatically apply verified responses, updates and cancellations to existing events.
    /// Require the receiving account's trusted verdict for the organizer or responding attendee.
    /// Leave other invitations pending. Disabled by default.
    #[serde(default)]
    pub auto_apply: bool,
}

impl CalendarPrefs {
    pub fn twelve_hour(&self) -> bool {
        self.time_format.as_deref().is_some_and(|f| f.trim().to_ascii_lowercase().starts_with("12"))
    }

    pub fn sunday_first(&self) -> bool {
        self.week_start.as_deref().is_some_and(|w| w.eq_ignore_ascii_case("sunday"))
    }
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

impl Account {
    pub(crate) fn has_stored_client_secret(&self) -> bool {
        matches!(self.auth, Auth::Oauth2 { client_secret_stored: true, .. })
    }

    pub fn maildir_leaf(&self) -> std::path::PathBuf {
        self.maildir_name.as_deref().map(std::path::PathBuf::from)
            .unwrap_or_else(|| crate::maildir::account_dir(&self.name))
    }

    pub fn label(&self) -> &str {
        self.display_name.as_deref().unwrap_or(&self.name)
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

#[derive(Deserialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct ViewPrefs {
    /// HTML mail opens as: "clean" (default), "original" or "text".
    pub default: DefaultView,
    /// Seconds after the preview appears. Zero marks it read immediately.
    pub mark_read_seconds: u16,
    /// Animate wheel scrolling by default. Disable for immediate scrolling on remote
    /// desktops.
    pub smooth_scrolling: bool,
    /// Message list lines per mouse-wheel step (None: GTK's own step).
    pub list_scroll_lines: Option<f64>,
    /// A desktop notification for new mail in the inboxes (default on).
    pub notify: bool,
    /// Show the All Inboxes unread count on the application icon.
    pub unread_badge: bool,
    /// Keep syncing and delivering reminders after the last window closes.
    pub background: bool,
    pub start_at_login: bool,
    pub start_hidden: bool,
    pub tray_events: bool,
    /// Message lines per wheel step. Accepts fractional values. Unset uses the default
    /// step.
    pub message_scroll_lines: Option<f64>,
}

impl ViewPrefs {
    pub fn mark_read_delay(&self) -> Duration {
        Duration::from_secs(self.mark_read_seconds.into())
    }
}

fn yes() -> bool {
    true
}

impl Default for ViewPrefs {
    fn default() -> Self {
        ViewPrefs { default: DefaultView::Clean, mark_read_seconds: 1, smooth_scrolling: true, list_scroll_lines: None, message_scroll_lines: None, notify: true, unread_badge: true,
            background: false, start_at_login: false, start_hidden: false, tray_events: false }
    }
}

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum DefaultView {
    /// the HTML's structure in the desktop's font and colors
    #[default]
    Clean,
    /// the HTML as the sender designed it (nothing loads)
    Original,
    /// the sender's text version (Clean when there is none, or it's only a stub)
    Text,
}

impl DefaultView {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Original => "original",
            Self::Text => "text",
        }
    }

    /// Renderer mode and whether to display the original HTML layout.
    pub fn choice(self) -> (thurn_render::Choice, bool) {
        match self {
            DefaultView::Clean => (thurn_render::Choice::Html, false),
            DefaultView::Original => (thurn_render::Choice::Html, true),
            DefaultView::Text => (thurn_render::Choice::Auto, false),
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "original" => DefaultView::Original,
            "text" => DefaultView::Text,
            _ => DefaultView::Clean,
        }
    }
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct ComposePrefs {
    /// New messages: "plain" (default) or "rich" (HTML with a text alternative).
    /// Replies and forwards follow the original message's format.
    #[serde(default)]
    pub format: Format,
    /// Hunspell dictionary, such as en_US or de_DE. An empty value uses the system
    /// locale. Set to "off" to disable spell checking.
    pub spell: Option<String>,
    /// Include the client name in outgoing mail. Omit version and platform.
    pub user_agent: Option<bool>,
}

impl ComposePrefs {
    pub fn user_agent(&self) -> bool {
        self.user_agent.unwrap_or(true)
    }
}

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    #[default]
    Plain,
    Rich,
}

/// Local filters. Attachment scanning requires an explicit opt-in.
#[derive(Deserialize, Clone, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct Filters {
    /// bogofilter: learns from your Junk folders and the mail you read.
    #[serde(default)]
    pub spam: FilterMode,
    #[serde(default)]
    pub virus: ClamMode,
    /// Only an explicit boolean opts into scanning new downloads. Older
    /// profiles used strings here for a discontinued scan schedule.
    #[serde(default, deserialize_with = "autoscan_setting")]
    pub autoscan: bool,
    /// Total messages per manual batch, including the selected message.
    pub batch_messages: Option<std::num::NonZeroU32>,
    /// Keep old profiles readable and preserve their single-message opt-out.
    #[serde(rename = "batch_mib")]
    pub legacy_batch_mib: Option<u32>,
}

fn autoscan_setting<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    match toml::Value::deserialize(d)? {
        toml::Value::Boolean(on) => Ok(on),
        toml::Value::String(_) => Ok(false),
        _ => Err(serde::de::Error::custom("autoscan must be true or false")),
    }
}

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ClamMode {
    Auto,
    Daemon,
    Console,
    #[default]
    Off,
}

impl Filters {
    pub fn batch_size(&self) -> usize {
        self.batch_messages.map(|n| n.get() as usize)
            .unwrap_or(if self.legacy_batch_mib == Some(0) { 1 } else { 200 })
    }

    pub fn scan_incoming(&self) -> bool {
        self.autoscan && matches!(self.virus, ClamMode::Daemon | ClamMode::Auto)
    }
}

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum FilterMode {
    #[default]
    Auto,
    Off,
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
        self.keyserver.as_deref().unwrap_or(crate::crypto::DEFAULT_KEYSERVER)
    }
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Account {
    /// Immutable storage key. Old profiles retain their original name as a
    /// storage alias so their Maildir, tokens and sync state stay in place.
    #[serde(alias = "id")]
    pub name: String,
    pub display_name: Option<String>,
    #[serde(default = "yes")]
    pub mail_enabled: bool,
    /// Maildir ownership passed to a separate local archive. Keep PIM credentials.
    #[serde(default)]
    pub mail_archived: bool,
    /// The addresses this account sends and receives as. The first one is
    /// the default From address.
    #[serde(rename = "identity")]
    pub identities: Vec<Identity>,
    /// Configure one incoming transport: IMAP, JMAP, or Graph mail.
    pub imap: Option<Imap>,
    pub jmap: Option<Jmap>,
    /// Outgoing mail. Uses the same sign-in as IMAP.
    pub smtp: Option<Smtp>,
    pub auth: Auth,
    #[serde(default)]
    pub sync: SyncPolicy,
    /// Trust Authentication-Results headers from this authserv-id or a matching suffix,
    /// such as messagingengine.com. Defaults are available for Fastmail, Microsoft 365,
    /// and Gmail. Without it (and on other servers) no sender counts as verified, so
    /// `[calendar] auto_apply` applies nothing from this account.
    pub trusted_auth: Option<String>,
    /// Color for this account in the GUI ("#rrggbb"); default from a palette.
    pub color: Option<String>,
    /// Server folder overrides for standard roles such as Inbox, Drafts, and Sent.
    #[serde(default)]
    pub folders: FolderRoles,
    /// `[account.dav]`: the address books (CardDAV) for this account.
    /// Present = used; every field is optional.
    pub dav: Option<Dav>,
    /// `[account.cal]`: the calendars (CalDAV), same fields as `[account.dav]`.
    pub cal: Option<Dav>,
    /// Parent directory for the account's Maildir. Each account has a named subdirectory.
    /// Defaults to ~/.local/share/thurn/mail under the standard data path. Changing this
    /// setting moves the mail when the store reopens.
    pub mail_dir: Option<String>,
    /// A renamed directory on disk. The account and credential keys stay fixed.
    pub maildir_name: Option<String>,
    /// `[account.graph]`: Microsoft 365 mail through Microsoft Graph.
    pub graph: Option<GraphMail>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GraphMail {
    /// Receive Microsoft 365 mail through Graph. Older accounts default to IMAP.
    #[serde(default)]
    pub receive: bool,
    /// Request Graph send permission when enabled or when SMTP is absent. Sign in again after
    /// enabling it. Large messages can fall back to SMTP. SMTP authentication failures can fall
    /// back to Graph only with prior consent.
    #[serde(default)]
    pub send: bool,
}

/// `[account.dav]`. With nothing set: Fastmail and Google are known, other
/// servers are found from the mail server's /.well-known/carddav; signs in
/// with the account's own password or OAuth token.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Dav {
    /// Sync this address book using the mail account’s JMAP Contacts capability.
    #[serde(default)]
    pub jmap: bool,
    /// Additional mail accounts whose invitations may go into this calendar.
    #[serde(default)]
    pub mail_accounts: Vec<String>,
    /// Additional destinations for this service's credentials, for example
    /// `allowed_origins = ["https://dav-storage.example.org:8443"]`.
    #[serde(default)]
    pub allowed_origins: Vec<String>,
    /// Disable address-book sync while preserving service settings.
    pub enabled: Option<bool>,
    /// Server URL, e.g. "https://dav.example.org/" (any URL on it will do).
    pub url: Option<String>,
    /// DAV username override. Defaults to the mail username.
    pub user: Option<String>,
    /// A separate (app) password: Fastmail needs one with CalDAV/CardDAV access.
    pub password_cmd: Option<String>,
    pub password: Option<String>,
    /// Name of the Google mail account providing OAuth credentials.
    pub oauth_account: Option<String>,
}

/// Configure a standalone CardDAV or CalDAV service independently of mail accounts.
#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DavAccount {
    /// Additional destinations for this service's credentials, for example
    /// `allowed_origins = ["https://dav-storage.example.org:8443"]`.
    #[serde(default)]
    pub allowed_origins: Vec<String>,
    /// Immutable storage key. Old profiles retain their original name as a
    /// storage alias so their Maildir, tokens and sync state stay in place.
    #[serde(alias = "id")]
    pub name: String,
    pub display_name: Option<String>,
    /// "carddav" or "caldav"
    pub kind: DavKind,
    /// Server URL (any URL on the server: the rest is found from there).
    pub url: String,
    pub user: String,
    pub password_cmd: Option<String>,
    /// Plain (app) password in the config file.
    pub password: Option<String>,
    /// Name of the Google mail account providing OAuth credentials.
    pub oauth_account: Option<String>,
    /// Disable this account while retaining its settings.
    pub enabled: Option<bool>,
    /// Restrict CalDAV invitations to listed mail accounts. An empty list disables access. When
    /// unset, require an exact match between the DAV username and a mail identity.
    pub mail_accounts: Option<Vec<String>>,
}

#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DavKind {
    Carddav,
    Caldav,
}

impl DavKind {
    pub fn label(self) -> &'static str {
        match self {
            DavKind::Carddav => "Contacts (CardDAV)",
            DavKind::Caldav => "Calendars (CalDAV)",
        }
    }
}

impl DavAccount {
    /// Convert standalone DAV settings to the per-account representation.
    pub fn settings(&self) -> Dav {
        Dav {
            jmap: false,
            mail_accounts: self.mail_accounts.clone().unwrap_or_default(),
            allowed_origins: self.allowed_origins.clone(),
            enabled: self.enabled,
            url: Some(self.url.clone()),
            user: Some(self.user.clone()),
            password_cmd: self.password_cmd.clone(),
            password: self.password.clone(),
            oauth_account: self.oauth_account.clone(),
        }
    }
}

/// `[account.folders]`: server folder names for the standard roles, when
/// the server doesn't mark them (or marks the wrong ones). Unset = detected.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FolderRoles {
    pub inbox: Option<String>,
    pub drafts: Option<String>,
    pub sent: Option<String>,
    pub junk: Option<String>,
    pub trash: Option<String>,
    pub archive: Option<String>,
    pub templates: Option<String>,
}

impl FolderRoles {
    fn get(&self, role: &str) -> Option<&str> {
        match role {
            "inbox" => self.inbox.as_deref(),
            "drafts" => self.drafts.as_deref(),
            "sent" => self.sent.as_deref(),
            "junk" => self.junk.as_deref(),
            "trash" => self.trash.as_deref(),
            "archive" => self.archive.as_deref(),
            "templates" => self.templates.as_deref(),
            _ => None,
        }
    }

    /// Resolve the folder role. Explicit assignments override detected roles and displace
    /// any other folder detected for the same role.
    pub fn role<'a>(&self, name: &str, detected: Option<&'a str>) -> Option<&'a str> {
        const ROLES: [&str; 7] = ["inbox", "drafts", "sent", "junk", "trash", "archive", "templates"];
        if let Some(r) = ROLES.iter().find(|r| self.get(r).is_some_and(|n| n == name)) {
            return Some(r);
        }
        // Identify Templates by name because IMAP defines no special-use role for it.
        let leaf = name.rsplit(['/', '.']).next().unwrap_or(name);
        let detected = detected.or_else(|| leaf.eq_ignore_ascii_case("templates").then_some("templates"));
        detected.filter(|d| self.get(d).is_none())
    }
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    /// `me@example.com`, or a pattern like `*@me.anonaddy.me` for alias
    /// services and catch-all domains (`*` = any run of characters).
    pub address: String,
    /// Display name for the From header.
    pub name: Option<String>,
    /// Sign every message from this address by default.
    #[serde(default)]
    pub sign: bool,
    /// Encrypt new messages: "never" (default), "always", or "when-possible"
    /// (every recipient has a key in your keyring).
    #[serde(default)]
    pub encrypt: crate::crypto::EncryptPolicy,
    /// "pgp" (default) or "smime": what `sign` and encryption use.
    #[serde(default)]
    pub crypto: crate::crypto::Protocol,
    /// OpenPGP key to sign with (fingerprint or key id). Default: the key
    /// whose user id is this address.
    pub pgp_key: Option<String>,
    /// S/MIME certificate to sign with (fingerprint). Default: by address.
    pub smime_key: Option<String>,
    /// The `[[signature]]` (by name) added below new text, after the
    /// standard "-- " line.
    pub use_signature: Option<String>,
    /// Legacy inline signature. Settings migrates it to a named signature.
    pub signature: Option<String>,
    /// The same signature with formatting, for rich-text messages (the
    /// editor's own HTML; `signature` is its plain-text version).
    pub signature_html: Option<String>,
    /// Default calendar for invitations sent to this identity. Use the calendar name or
    /// account/name.
    pub calendar: Option<String>,
}

impl Identity {
    /// Signing/encryption defaults for mail from this identity.
    pub fn security(&self) -> crate::crypto::Security {
        use crate::crypto::EncryptPolicy;
        crate::crypto::Security {
            sign: self.sign,
            encrypt: self.encrypt == EncryptPolicy::Always,
            auto: self.encrypt == EncryptPolicy::WhenPossible,
            protocol: self.crypto,
            key: self.key_for(self.crypto),
        }
    }

    pub fn key_for(&self, p: crate::crypto::Protocol) -> Option<String> {
        match p {
            crate::crypto::Protocol::Pgp => self.pgp_key.clone(),
            crate::crypto::Protocol::Smime => self.smime_key.clone(),
        }
    }

    pub fn matches(&self, addr: &str) -> bool {
        glob(&self.address.to_ascii_lowercase(), &addr.trim().to_ascii_lowercase())
    }
}

/// `*` matches any run of characters; everything else literally.
fn glob(pat: &str, s: &str) -> bool {
    match pat.split_once('*') {
        None => pat == s,
        Some((head, rest)) => {
            let Some(s) = s.strip_prefix(head) else { return false };
            (0..=s.len()).filter(|i| s.is_char_boundary(*i)).any(|i| glob(rest, &s[i..]))
        }
    }
}

impl Account {
    pub fn require_mail(&self) -> Result<()> {
        anyhow::ensure!(self.mail_enabled, "Mail is disabled for {}.", self.name);
        Ok(())
    }

    pub fn user(&self) -> &str {
        match (&self.imap, &self.jmap) {
            (Some(i), _) => &i.user,
            (None, Some(j)) => &j.user,
            (None, None) if self.receives_graph() => self.identities.first().map_or("", |i| i.address.as_str()),
            (None, None) => "",
        }
    }

    pub fn jmap_contacts(&self) -> bool {
        self.dav.as_ref().is_some_and(|d| d.jmap)
    }

    pub fn jmap_calendars(&self) -> bool {
        self.cal.as_ref().is_some_and(|c| c.jmap)
    }

    pub(crate) fn jmap_base(&self) -> Option<&str> {
        self.jmap.as_ref().map(|j| j.url.as_str()).or_else(|| {
            ((self.jmap_contacts() || self.jmap_calendars()) && self.fastmail_server() && matches!(self.auth, Auth::Oauth2 { provider: Provider::Fastmail, .. }))
                .then_some("https://api.fastmail.com")
        })
    }

    pub fn google_server(&self) -> bool {
        self.imap.is_some() && self.check_mail_for(Provider::Google).is_ok()
    }

    pub fn oauth_provider(&self) -> Option<Provider> {
        if let Auth::Oauth2 { provider, .. } = self.auth { Some(provider) } else { None }
    }

    pub(crate) fn check_oauth_mail(&self) -> Result<()> {
        if let Some(provider) = self.oauth_provider() { self.check_mail_for(provider)?; }
        Ok(())
    }

    fn check_mail_for(&self, provider: Provider) -> Result<()> {
        let (imap, smtp): (&[&str], &[&str]) = match provider {
            Provider::Google => (&["imap.gmail.com", "imap.googlemail.com"], &["smtp.gmail.com", "smtp.googlemail.com"]),
            Provider::Microsoft => (&["outlook.office365.com", "outlook.office.com"], &["smtp.office365.com", "smtp-mail.outlook.com"]),
            Provider::Fastmail => (&["imap.fastmail.com"], &["smtp.fastmail.com"]),
        };
        let check = |host: &str, security, allowed: &[&str]| -> Result<()> {
            anyhow::ensure!(security != Security::Plain && allowed.iter().any(|h| host.eq_ignore_ascii_case(h)),
                "{}: {provider:?} sign-in requires a secure {provider:?} server. Check {host} or use a separate password.", self.label());
            Ok(())
        };
        if let Some(i) = &self.imap { check(&i.host, i.security, imap)?; }
        if let Some(s) = &self.smtp { check(&s.host, s.security, smtp)?; }
        if let Some(j) = &self.jmap {
            anyhow::ensure!(provider == Provider::Fastmail && j.url.trim_end_matches('/') == "https://api.fastmail.com",
                "{}: JMAP sign-in requires a Fastmail incoming server and Fastmail OAuth", self.label());
        }
        Ok(())
    }

    pub fn fastmail_server(&self) -> bool {
        self.imap.as_ref().is_some_and(|i| i.host.eq_ignore_ascii_case("imap.fastmail.com") && i.security != Security::Plain)
            || self.jmap.as_ref().is_some_and(|j| j.url.trim_end_matches('/') == "https://api.fastmail.com")
    }

    pub fn receives_graph(&self) -> bool { self.graph.as_ref().is_some_and(|g| g.receive) }

    pub fn is_jmap(&self) -> bool {
        self.jmap.is_some()
    }

    /// Signs in to Microsoft (365 or outlook.com).
    pub fn is_microsoft(&self) -> bool {
        matches!(self.auth, Auth::Oauth2 { provider: Provider::Microsoft, .. })
    }

    /// Mail goes out through Microsoft Graph (asked for, or no SMTP set).
    pub fn sends_through_graph(&self) -> bool {
        self.is_microsoft() && !self.is_jmap() && (self.graph.as_ref().is_some_and(|g| g.send) || self.smtp.is_none())
    }

    /// Check that the tag can be represented by this account's mail protocol.
    pub fn validate_keyword(&self, keyword: &str) -> Result<()> {
        if self.imap.is_some() && (keyword.is_empty() || !keyword.chars().all(|c| c.is_ascii_graphic() && !"(){]%*\"\\".contains(c))) {
            bail!("{}: {keyword:?} is not a valid IMAP keyword", self.name);
        }
        Ok(())
    }

    /// Human-readable server description.
    pub fn server(&self) -> String {
        match (&self.imap, &self.jmap) {
            (Some(i), _) => format!("imap {}:{}", i.host, i.port()),
            (None, Some(j)) => format!("jmap {}", j.url),
            (None, None) if self.receives_graph() => "Microsoft Graph".into(),
            (None, None) => "no server".into(),
        }
    }

    pub fn identity(&self, addr: &str) -> Option<&Identity> {
        self.identities.iter().find(|id| id.matches(addr))
    }

    pub fn is_me(&self, addr: &str) -> bool {
        self.identities.iter().any(|id| id.matches(addr))
    }
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Jmap {
    /// Server base URL; the session is found at <url>/.well-known/jmap
    /// (e.g. https://api.fastmail.com).
    pub url: String,
    pub user: String,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Imap {
    pub host: String,
    pub port: Option<u16>,
    #[serde(default)]
    pub security: Security,
    pub user: String,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Smtp {
    pub host: String,
    pub port: Option<u16>,
    /// tls = port 465, starttls = port 587.
    #[serde(default)]
    pub security: Security,
    /// Defaults to the IMAP user.
    pub user: Option<String>,
    #[serde(default)]
    pub save_sent: SaveSent,
}

impl Smtp {
    pub fn port(&self) -> u16 {
        self.port.unwrap_or(match self.security {
            Security::Tls => 465,
            Security::Starttls => 587,
            Security::Plain => 25,
        })
    }

    /// Save a sent copy on the client when the server does not file one. Microsoft 365
    /// and Gmail file sent copies automatically.
    pub fn client_saves_sent(&self) -> bool {
        match self.save_sent {
            SaveSent::Client => true,
            SaveSent::Server => false,
            SaveSent::Auto => {
                let h = self.host.to_ascii_lowercase();
                !["office365.com", "outlook.com", "gmail.com", "googlemail.com"].iter().any(|d| h.ends_with(d))
            }
        }
    }
}

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum SaveSent {
    /// Server-side copy for Microsoft 365 and Gmail, client copy otherwise.
    #[default]
    Auto,
    Client,
    Server,
}

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Security {
    #[default]
    Tls,
    Starttls,
    /// Unencrypted. Only for loopback bridges and test servers.
    Plain,
}

impl Security {
    /// Validate before connecting or retrieving a password. Pin plaintext
    /// localhost to the loopback interface even if the system resolver disagrees.
    pub(crate) fn connect_host<'a>(self, host: &'a str, service: &str) -> Result<&'a str> {
        if self != Self::Plain {
            return Ok(host);
        }
        anyhow::ensure!(thurn_dav::loopback_host(host),
            "Choose TLS or STARTTLS for remote {service}. Plain connections require a loopback address.");
        if host.eq_ignore_ascii_case("localhost") {
            return Ok("127.0.0.1");
        }
        Ok(host.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(host))
    }
}

impl Imap {
    pub fn port(&self) -> u16 {
        self.port.unwrap_or(if self.security == Security::Tls { 993 } else { 143 })
    }
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "method", rename_all = "lowercase", deny_unknown_fields)]
pub enum Auth {
    Password {
        /// Shell command printing the password, e.g. `pass show mail/work`.
        password_cmd: Option<String>,
        /// Plain password in the config file. Prefer password_cmd.
        password: Option<String>,
    },
    /// API token sent as a Bearer token (e.g. Fastmail JMAP).
    Token {
        token_cmd: Option<String>,
        token: Option<String>,
    },
    Oauth2 {
        provider: Provider,
        /// Optional override for the registration supplied at build time.
        #[serde(default)]
        client_id: Option<String>,
        /// Legacy inline secret, readable until migrated to secure storage.
        client_secret: Option<String>,
        #[serde(default)]
        client_secret_stored: bool,
        /// Microsoft tenant: "common", "organizations", or a tenant id.
        #[serde(default = "default_tenant")]
        tenant: String,
    },
}

fn default_tenant() -> String {
    "common".into()
}

#[derive(Deserialize, serde::Serialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Fastmail,
    Microsoft,
    Google,
}

/// Limit remote queries to the configured retention window.
#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct SyncPolicy {
    /// Age range for listing message headers.
    #[serde(deserialize_with = "de_window")]
    pub headers: Window,
    /// Which messages to download in full (for offline reading and body search).
    /// Messages outside this window are fetched when opened.
    #[serde(deserialize_with = "de_window")]
    pub bodies: Window,
    /// Fetch bodies over this size only when opened.
    #[serde(deserialize_with = "de_size")]
    pub max_body_size: u64,
    /// Attachment download policy: "all", "none", or a size limit such as "1M". Deferred
    /// parts remain on the server until requested with thurn-cli complete.
    #[serde(deserialize_with = "de_attachments")]
    pub attachments: Attachments,
    /// Folders kept open with IMAP IDLE for instant push.
    pub watch: Vec<String>,
    /// How often every other folder is checked.
    #[serde(deserialize_with = "de_duration")]
    pub poll_interval: Duration,
    /// Microsoft Graph Inbox delta checks run independently of other folders.
    #[serde(deserialize_with = "de_duration")]
    pub graph_inbox_interval: Duration,
    /// Folders never synced (exact names, e.g. "[Gmail]/All Mail").
    pub exclude: Vec<String>,
    /// Server action for messages deleted by another Maildir client.
    pub local_delete: LocalDelete,
}

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum LocalDelete {
    /// Move it to the server's Trash folder (expunge if already in Trash).
    #[default]
    Trash,
    /// Expunge it on the server.
    Expunge,
    /// Stop storing a local copy and retain the server message.
    Ignore,
}

impl Default for SyncPolicy {
    fn default() -> Self {
        Self {
            headers: Window::All,
            bodies: Window::Days(365),
            max_body_size: 25 << 20,
            attachments: Attachments::All,
            watch: vec!["INBOX".into()],
            poll_interval: Duration::from_secs(300),
            graph_inbox_interval: Duration::from_secs(30),
            exclude: vec![],
            local_delete: LocalDelete::Trash,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Attachments {
    All,
    /// Keep attachments up to this many bytes (0 = none).
    UpTo(u64),
}

fn parse_attachments(s: &str) -> Result<Attachments> {
    match s.trim().to_ascii_lowercase().as_str() {
        "all" => Ok(Attachments::All),
        "none" => Ok(Attachments::UpTo(0)),
        other => parse_size(other).map(Attachments::UpTo).with_context(|| "attachments: all, none, or a size like 1M"),
    }
}

fn de_attachments<'de, D: Deserializer<'de>>(d: D) -> Result<Attachments, D::Error> {
    parse_attachments(&String::deserialize(d)?).map_err(serde::de::Error::custom)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Window {
    All,
    None,
    Days(u32),
}

impl Window {
    /// Earliest unix timestamp inside the window (None = no limit).
    pub fn since(self) -> Option<i64> {
        match self {
            Window::All => None,
            Window::None => Some(i64::MAX),
            Window::Days(d) => Some(jiff::Timestamp::now().as_second() - d as i64 * 86400),
        }
    }
}

pub fn parse_window(s: &str) -> Result<Window> {
    let s = s.trim().to_ascii_lowercase();
    match s.as_str() {
        "all" => return Ok(Window::All),
        "none" => return Ok(Window::None),
        _ => {}
    }
    let (n, unit) = number_unit(&s)?;
    let n = u32::try_from(n).context("sync window too large")?;
    let scale = match unit {
        "d" => 1,
        "w" => 7,
        "m" | "mo" => 30,
        "y" => 365,
        _ => bail!("bad window {s:?}: use all, none, or e.g. 30d, 12w, 6m, 2y"),
    };
    Ok(Window::Days(n.checked_mul(scale).context("sync window too large")?))
}

pub fn parse_size(s: &str) -> Result<u64> {
    let s = s.trim().to_ascii_uppercase();
    let s = s.trim_end_matches('B');
    let (n, unit) = number_unit(s)?;
    let mult = match unit { "K" => 1 << 10, "M" => 1 << 20, "G" => 1 << 30, "" => 1, _ => bail!("bad size {s:?}") };
    n.checked_mul(mult).filter(|&size| size <= i64::MAX as u64).context("size too large")
}

pub fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    let (n, unit) = number_unit(s)?;
    let scale = match unit {
        "s" | "" => 1,
        "m" => 60,
        "h" => 3600,
        _ => bail!("bad duration {s:?}: use e.g. 30s, 5m, 1h"),
    };
    let interval = Duration::from_secs(n.checked_mul(scale).context("duration too large")?);
    std::time::Instant::now().checked_add(interval).context("poll deadline out of range")?;
    Ok(interval)
}

#[test]
fn unit_parsers_reject_overflow() {
    assert!(parse_window("99999999y").is_err());
    assert!(parse_size("99999999999G").is_err());
    assert!(parse_size("9223372036854775808").is_err());
    assert_eq!(parse_size("9223372036854775807").unwrap(), i64::MAX as u64);
    assert!(parse_duration("18446744073709551615s").is_err());
    assert!(parse_duration("9999999999999999h").is_err());
}

fn de_window<'de, D: Deserializer<'de>>(d: D) -> Result<Window, D::Error> {
    parse_window(&String::deserialize(d)?).map_err(serde::de::Error::custom)
}
fn de_size<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    parse_size(&String::deserialize(d)?).map_err(serde::de::Error::custom)
}
fn de_duration<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
    parse_duration(&String::deserialize(d)?).map_err(serde::de::Error::custom)
}

pub const EXAMPLE: &str = r#"# thurn configuration. One [[account]] block per mailbox.
# Sync windows use m or mo for 30 days. Poll intervals and relative Send-At use m for minutes.

# [[account]]
# Use Add Account or thurn-cli account add to generate a fresh ID.
# Keep the id (or legacy name) unchanged. It identifies local mail and credentials.
# To rename an account, edit display_name. The sender's name is under account.identity.
# name = "home"                       # Legacy storage key
# display_name = "Home"
# mail_dir = "/mnt/data/mail"          # Maildir location (default: mail/ in the data directory)
#
# [[account.identity]]                # One block per address. The first is the default sender.
# address = "me@example.com"
# name = "My Name"
#
# [[account.identity]]
# address = "*@me.anonaddy.me"        # Replies preserve the exact matching alias
#
# [account.imap]
# host = "imap.example.com"
# user = "me@example.com"
# # port = 993
# # security = "tls"                 # tls | starttls | plain (loopback only)
#
# [account.smtp]
# host = "smtp.example.com"
# # security = "tls"                 # tls (465) | starttls (587)
# # save_sent = "auto"               # auto | client | server (Choose where sent messages are filed)
#
# [account.auth]
# method = "password"
# password_cmd = "pass show mail/home"
#
# [account.dav]                       # CardDAV contacts. Use [account.cal] for CalDAV.
# url = "https://dav.example.org/"
# # allowed_origins = ["https://storage.example.org:8443"]  # Additional servers trusted with this service's credentials
#
# [account.sync]
# headers = "all"                     # all | none | 30d | 12w | 6m | 2y
# bodies = "1y"                       # Download full messages within this age limit
# max_body_size = "25M"               # Fetch larger messages when opened
# attachments = "all"                 # all | none | size limit (e.g. 1M)
#                                     # Fetch deferred parts with thurn-cli complete
# watch = ["INBOX"]                   # Folders monitored with IMAP IDLE
# poll_interval = "5m"                # Other Graph folders or folders outside the watch list
# graph_inbox_interval = "30s"        # Graph Inbox only. Folder discovery runs every 30 minutes.
# exclude = []
# local_delete = "trash"              # Action when another client deletes a Maildir message: trash | expunge | ignore

# Microsoft 365 with IMAP and SMTP:
# [[account]]
# name = "work"                       # Legacy storage key
# display_name = "Work"
# [[account.identity]]
# address = "me@company.com"
# [account.imap]
# host = "outlook.office365.com"
# user = "me@company.com"
# [account.smtp]
# host = "smtp.office365.com"
# security = "starttls"
# [account.auth]
# method = "oauth2"
# provider = "microsoft"
# # client_id = "<your Azure app id>"  # default: build-time registration, if set
# # tenant = "common"
# Then run: thurn-cli auth work
"#;

fn validate_dav(url: Option<&str>, origins: &[String]) -> Result<()> {
    if let Some(url) = url {
        thurn_dav::AllowedOrigins::new(&thurn_dav::server_url(url)?, origins)?;
    } else {
        // Provider presets always start on HTTPS.
        for origin in origins {
            thurn_dav::approved_origin(origin)?;
            anyhow::ensure!(reqwest::Url::parse(origin)?.scheme() == "https", "Use HTTPS for additional DAV servers");
        }
    }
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
            match crate::platform::filesystem::publish_new(dir, path, crate::accounts::initial_config().as_bytes()) {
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

    /// Read an existing profile without creating files or directories.
    pub fn read(path: &std::path::Path) -> Result<Option<Self>> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let cfg: Config = toml::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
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

    /// Reject insecure endpoints before publishing new or edited settings.
    pub fn validate(cfg: &Config) -> Result<()> {
        Self::validate_structure(cfg)?;
        cfg.validate_transports(None)
    }

    // Let users correct multiple legacy accounts one at a time. Never
    // grandfather a new or changed account, including a restored backup.
    pub(crate) fn validate_transports(&self, previous: Option<&Config>) -> Result<()> {
        for a in &self.accounts {
            if previous.is_some_and(|old| old.accounts.contains(a)) { continue; }
            anyhow::ensure!(crate::oauth::store_key::safe(&a.name), "Invalid account storage key");
            if let Some(im) = &a.imap {
                im.security.connect_host(&im.host, "IMAP").with_context(|| a.label().to_owned())?;
            }
            if let Some(smtp) = &a.smtp {
                smtp.security.connect_host(&smtp.host, "SMTP").with_context(|| a.label().to_owned())?;
            }
            if let Some(jmap) = &a.jmap {
                crate::jmap::server_url(&jmap.url).with_context(|| format!("{} JMAP", a.label()))?;
            }
            for (service, dav) in [("CardDAV", &a.dav), ("CalDAV", &a.cal)] {
                if let Some(dav) = dav {
                    validate_dav(dav.url.as_deref(), &dav.allowed_origins)
                        .with_context(|| format!("{} {service}", a.label()))?;
                }
            }
        }
        for d in &self.dav {
            if previous.is_some_and(|old| old.dav.contains(d)) { continue; }
            anyhow::ensure!(crate::oauth::store_key::safe(&d.name), "Invalid account storage key");
            validate_dav(Some(&d.url), &d.allowed_origins).with_context(|| format!("DAV account {}", d.name))?;
        }
        for s in &self.subscriptions {
            if previous.is_some_and(|old| old.subscriptions.contains(s)) { continue; }
            crate::calendar::checked_feed_url(&s.url).with_context(|| format!("Calendar feed {}", s.name))?;
        }
        Ok(())
    }

    pub(crate) fn validate_structure(cfg: &Config) -> Result<()> {
        let mut keys = std::collections::HashSet::new();
        for key in cfg.accounts.iter().map(|a| &a.name).chain(cfg.dav.iter().map(|d| &d.name)) {
            #[cfg(windows)]
            crate::maildir::validate_name(key)?;
            // Match the credential store's platform folding. Preserve distinct
            // Unix keys on case-sensitive systems and old names when reading.
            let folded = if cfg!(any(windows, target_os = "macos")) { key.to_lowercase() } else { key.clone() };
            anyhow::ensure!(keys.insert(folded), "Account storage keys collide");
        }
        for a in &cfg.accounts {
            if let Some(leaf) = &a.maildir_name { crate::maildir::validate_name(leaf)?; }
            anyhow::ensure!(!a.mail_archived || !a.mail_enabled,
                "Mail was archived for {}. Add a new account to sync mail again.", a.label());
            crate::dav_client::validate_oauth(cfg, a)?;
            if let Some(cal) = &a.cal && let Some(name) = cal.mail_accounts.iter().find(|n| cfg.account(n).is_err()) {
                bail!("account {}: calendar invitation source {name:?} is not a configured mail account", a.name);
            }
            if a.dav.as_ref().is_some_and(|dav| !dav.mail_accounts.is_empty()) {
                bail!("account {}: mail_accounts belongs in calendar settings", a.name);
            }
            if [a.imap.is_some(), a.jmap.is_some(), a.receives_graph()].into_iter().filter(|v| *v).count() != 1 {
                bail!("account {}: configure exactly one incoming mail protocol (IMAP, JMAP or Microsoft Graph)", a.name);
            }
            anyhow::ensure!(!a.receives_graph() || a.is_microsoft(), "Graph mail requires Microsoft OAuth");
            if a.jmap_contacts() {
                anyhow::ensure!(a.jmap_base().is_some() && a.dav.as_ref().is_some_and(|d| d.url.is_none()), "JMAP contacts require JMAP mail or Fastmail OAuth, and a separate CardDAV URL cannot be set");
            }
            if a.jmap_calendars() {
                anyhow::ensure!(a.jmap_base().is_some() && a.cal.as_ref().is_some_and(|c| c.url.is_none()), "JMAP calendars require JMAP mail or Fastmail OAuth, and cannot use a CalDAV URL");
            }
            a.check_oauth_mail()?;
            if a.identities.is_empty() {
                bail!("account {}: add at least one [[account.identity]] with an address", a.name);
            }
            if let Some(id) = a.identities.iter().find(|id| !id.address.contains('@')) {
                bail!("account {}: identity {:?} is not an email address", a.name, id.address);
            }
            for id in &a.identities {
                if let Some(n) = &id.use_signature
                    && !cfg.signatures.iter().any(|s| &s.name == n)
                {
                    bail!("account {}: identity {} uses signature {n:?}, which isn't a [[signature]]", a.name, id.address);
                }
            }
        }
        for r in &cfg.rules {
            if crate::search::parse(&r.when).with_context(|| format!("rule {:?}", r.name))?.is_empty() {
                bail!("rule {:?}: say which mail it's for (when = \"from:…\")", r.name);
            }
            if let Some(a) = &r.account
                && !cfg.accounts.iter().any(|x| &x.name == a)
            {
                bail!("rule {:?}: no account {a:?}", r.name);
            }
            if r.trash && r.move_to.as_ref().is_some_and(|m| !m.is_empty()) {
                bail!("rule {:?}: move or trash, not both", r.name);
            }
        }
        let mut names = std::collections::HashMap::new();
        let mut ids = std::collections::HashSet::new();
        for (key, label) in cfg.account_labels() {
            anyhow::ensure!(key != LOCAL_PIM, "Reserved local storage key");
            anyhow::ensure!(!key.trim().is_empty() && !key.chars().any(char::is_control), "Invalid account key");
            anyhow::ensure!(!label.trim().is_empty() && !label.chars().any(char::is_control), "Enter an account display name");
            let id = account_id(key);
            anyhow::ensure!(ids.insert(id), "Duplicate account ID {id}");
            let id_text = id.to_string();
            for n in [key, label, id_text.as_str()] {
                if let Some(other) = names.insert(n.to_owned(), key) && other != key {
                    bail!("two accounts are named {n:?}");
                }
            }
        }
        for (i, local) in cfg.local.iter().enumerate() {
            anyhow::ensure!(!local.name.trim().is_empty() && !local.name.contains('/') && !local.name.chars().any(char::is_control), "invalid local mailbox name");
            anyhow::ensure!(local.path.is_absolute(), "choose an absolute Maildir path");
            anyhow::ensure!(!cfg.local[..i].iter().any(|other| other.path.starts_with(&local.path) || local.path.starts_with(&other.path)), "local mailbox paths overlap");
        }
        for d in &cfg.dav {
            if d.url.trim().is_empty() {
                bail!("account {}: set its server address", d.name);
            }
            if let Some(source) = &d.oauth_account {
                let kind = if d.kind == DavKind::Caldav { thurn_dav::Kind::Calendars } else { thurn_dav::Kind::Contacts };
                crate::dav_client::check_bearer(cfg.account(source)?, &d.url, &d.settings(), kind)?;
            }
            if let Some(m) = &d.mail_accounts {
                if d.kind != DavKind::Caldav && !m.is_empty() {
                    bail!("account {}: mail_accounts is for CalDAV accounts", d.name);
                }
                if let Some(o) = m.iter().find(|o| !cfg.accounts.iter().any(|a| &a.name == *o)) {
                    bail!("account {}: mail_accounts {o:?} is not a mail account", d.name);
                }
            }
        }
        Ok(())
    }

    /// Whether invitations received by mail account `mail_account` may go
    /// into its own calendars or a calendar account that lists it as an invitation source.
    pub fn calendar_usable_for(&self, mail_account: &str, cal_account: &str) -> bool {
        if cal_account == LOCAL_PIM && self.account(mail_account).is_ok_and(|a| a.mail_enabled) { return true; }
        if cal_account == mail_account {
            return true;
        }
        if let Ok(a) = self.account(cal_account) {
            return a.cal.as_ref().is_some_and(|cal| cal.mail_accounts.iter().any(|name| name == mail_account));
        }
        let Some(d) = self.dav.iter().find(|d| d.name == cal_account && d.kind == DavKind::Caldav) else { return false };
        match &d.mail_accounts {
            Some(m) => m.iter().any(|a| a == mail_account),
            None => self.account(mail_account).is_ok_and(|a| {
                let user = d.user.trim();
                a.identities.iter().any(|id| !id.address.contains('*') && id.address.trim().eq_ignore_ascii_case(user))
            }),
        }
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
        Ok(Account {
            name: name.to_owned(),
            display_name: Some(self.account_label(name).to_owned()),
            mail_enabled: false,
            mail_archived: false,
            identities: vec![],
            imap: None,
            jmap: None,
            smtp: None,
            auth: Auth::Password { password_cmd: d.and_then(|d| d.password_cmd.clone()), password: d.and_then(|d| d.password.clone()) },
            sync: Default::default(),
            trusted_auth: None,
            color: None,
            folders: Default::default(),
            dav: d.filter(|d| d.kind == DavKind::Carddav).map(DavAccount::settings),
            cal: d.filter(|d| d.kind == DavKind::Caldav).map(DavAccount::settings),
            mail_dir: None,
            maildir_name: None,
            graph: None,
        })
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
                Auth::Oauth2 { client_secret: Some(_), .. } => out.push(format!("{}: OAuth client secret", a.name)),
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

pub(crate) fn number_unit(s: &str) -> Result<(u64, &str)> {
    let s = s.trim();
    let (n, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    Ok((n.parse().with_context(|| format!("Invalid quantity {s:?}"))?, unit.trim_start()))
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
