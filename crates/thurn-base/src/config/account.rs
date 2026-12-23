use super::*;

impl Account {
    pub fn has_stored_client_secret(&self) -> bool {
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

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Account {
    /// Immutable storage key. Old profiles retain their original name as a
    /// storage alias so their Maildir, tokens and sync state stay in place.
    #[serde(alias = "id")]
    pub name: String,
    pub display_name: Option<String>,
    /// Pause the whole account without losing its service choices or local data.
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default = "yes")]
    pub mail_enabled: bool,
    /// Missing on older profiles. Preserve existing DAV task access only.
    pub tasks_enabled: Option<bool>,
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
    pub encrypt: protection::EncryptPolicy,
    /// "pgp" (default) or "smime": what `sign` and encryption use.
    #[serde(default)]
    pub crypto: protection::Protocol,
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
    pub fn security(&self) -> protection::Security {
        use protection::EncryptPolicy;
        protection::Security {
            sign: self.sign,
            encrypt: self.encrypt == EncryptPolicy::Always,
            auto: self.encrypt == EncryptPolicy::WhenPossible,
            protocol: self.crypto,
            key: self.key_for(self.crypto),
        }
    }

    pub fn key_for(&self, p: protection::Protocol) -> Option<String> {
        match p {
            protection::Protocol::Pgp => self.pgp_key.clone(),
            protection::Protocol::Smime => self.smime_key.clone(),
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
    fn empty(name: &str) -> Self {
        Self {
            name: name.to_owned(), display_name: None, enabled: true, mail_enabled: false, tasks_enabled: None, mail_archived: false,
            identities: vec![], imap: None, jmap: None, smtp: None, graph: None,
            auth: Auth::Password { password_cmd: None, password: None },
            sync: Default::default(), trusted_auth: None, color: None, folders: Default::default(),
            dav: None, cal: None, mail_dir: None, maildir_name: None,
        }
    }

    pub(super) fn pim_owner(name: &str, label: &str, dav: Option<&DavAccount>) -> Self {
        let mut owner = Self::empty(name);
        owner.display_name = Some(label.to_owned());
        if let Some(d) = dav {
            owner.auth = Auth::Password { password_cmd: d.password_cmd.clone(), password: d.password.clone() };
            match d.kind {
                DavKind::Carddav => owner.dav = Some(d.settings()),
                DavKind::Caldav => owner.cal = Some(d.settings()),
            }
        }
        owner
    }

    pub fn require_mail(&self) -> Result<()> {
        anyhow::ensure!(self.enabled, "Account {} is disabled.", self.name);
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

    pub fn calendars_enabled(&self) -> bool {
        self.cal.as_ref().is_some_and(|d| d.enabled != Some(false))
    }

    pub fn tasks_enabled(&self) -> bool {
        self.tasks_enabled.unwrap_or_else(|| self.calendars_enabled() && !self.jmap_calendars()
            && !endpoints::uses_graph(self) && !endpoints::google_dav(self))
    }

    pub fn jmap_calendars(&self) -> bool {
        self.cal.as_ref().is_some_and(|c| c.jmap)
    }

}
impl Account {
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
            (Some(i), _) if self.icloud_server() => format!("iCloud · IMAP {}:{}", i.host, i.port()),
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
    pub fn connect_host<'a>(self, host: &'a str, service: &str) -> Result<&'a str> {
        if self != Self::Plain {
            return Ok(host);
        }
        anyhow::ensure!(crate::origins::loopback_host(host),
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
        /// Google: use an app password for mail. OAuth covers the other services.
        #[serde(default)]
        mail_password: bool,
        /// Sources for that app password, as in the password method.
        password_cmd: Option<String>,
        password: Option<String>,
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
