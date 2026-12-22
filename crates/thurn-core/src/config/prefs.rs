use super::*;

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
    /// Debug includes library diagnostics. Trace adds Thurn detail only.
    /// IMAP wire and HTML parser logs are limited to warnings and errors.
    pub level: Option<String>,
    /// Redact names, addresses, quoted text, folders and file paths in logs. Enabled by default.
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
    /// Account-scoped collection IDs. Older files can contain a calendar name.
    pub default_calendar: Option<String>,
    pub default_task_list: Option<String>,
    /// Default event duration in minutes (60).
    pub default_minutes: Option<i64>,
    /// Default reminder lead time in minutes. Unset disables the reminder.
    pub default_alert: Option<i64>,
    /// Alerts as desktop notifications (default on).
    pub reminders: Option<bool>,
    /// Omit event titles and locations from desktop notifications and the tray.
    #[serde(default)]
    pub private_reminders: bool,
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

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ReadingWidth {
    #[default]
    Standard,
    Narrow,
    Wide,
    Full,
}

impl ReadingWidth {
    /// Approximate line length in a proportional body font.
    pub fn columns(self) -> Option<i32> {
        match self {
            Self::Standard => Some(76),
            Self::Narrow => Some(64),
            Self::Wide => Some(86),
            Self::Full => None,
        }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct ViewPrefs {
    /// HTML mail opens as: "clean" (default), "original" or "text".
    pub default: DefaultView,
    pub reading_width: ReadingWidth,
    // Accept profiles saved while the experimental renderer selector existed.
    #[serde(rename = "html_renderer")]
    pub _legacy_renderer: Option<serde::de::IgnoredAny>,
    /// Seconds after the preview appears. Zero marks it read immediately.
    pub mark_read_seconds: u16,
    /// Animate wheel scrolling by default. Disable for immediate scrolling on remote
    /// desktops.
    pub smooth_scrolling: bool,
    /// Message list lines per mouse-wheel step (None: GTK's own step).
    pub list_scroll_lines: Option<f64>,
    /// A desktop notification for new mail in the inboxes (default on).
    pub notify: bool,
    pub vip_only: bool,
    pub vip_verified: bool,
    /// Show counts without senders or subjects in mail notifications.
    pub private_notifications: bool,
    /// Show the All Inboxes unread count on the application icon.
    pub unread_badge: bool,
    /// Keep syncing and delivering reminders after the last window closes.
    pub background: bool,
    pub start_at_login: bool,
    pub start_hidden: bool,
    pub tray_events: bool,
    /// Show the optional macOS status item independently of window lifetime.
    pub macos_menu_bar: bool,
    /// Message lines per wheel step. Accepts fractional values. Unset uses the default
    /// step.
    pub message_scroll_lines: Option<f64>,
}

impl ViewPrefs {
    pub fn mark_read_delay(&self) -> Duration {
        Duration::from_secs(self.mark_read_seconds.into())
    }
}

pub(super) fn yes() -> bool {
    true
}

impl Default for ViewPrefs {
    fn default() -> Self {
        ViewPrefs { default: DefaultView::Clean, reading_width: ReadingWidth::default(), _legacy_renderer: None, mark_read_seconds: 1, smooth_scrolling: true, list_scroll_lines: None, message_scroll_lines: None, notify: true, vip_only: false, vip_verified: false, private_notifications: false, unread_badge: true,
            background: cfg!(target_os = "macos"), start_at_login: false, start_hidden: false, tray_events: false, macos_menu_bar: false }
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
    /// Desktop grace period. Zero submits immediately.
    pub undo_send_seconds: Option<u8>,
    /// New messages: "plain" (default) or "rich" (HTML with a text alternative).
    #[serde(default)]
    pub format: Format,
    /// Initial format for replies and forwards, independent of new messages.
    #[serde(default)]
    pub reply_format: ReplyFormat,
    /// Start below the quote only when replying to an explicit selection.
    #[serde(default)]
    pub reply_below_selection: bool,
    /// Hunspell dictionary, such as en_US or de_DE. An empty value uses the system
    /// locale. Set to "off" to disable spell checking.
    pub spell: Option<String>,
    /// Include the client name in outgoing mail. Omit version and platform.
    pub user_agent: Option<bool>,
}

impl ComposePrefs {
    pub fn undo_delay(&self) -> Duration {
        Duration::from_secs(self.undo_send_seconds.unwrap_or(10).min(60).into())
    }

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

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum ReplyFormat {
    #[default]
    Original,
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
