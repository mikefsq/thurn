//! Mail values shared by the store and the layers above it.
use crate::maildir::{ANSWERED, FORWARDED};
use mail_parser::MessageParser;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FlagColor {
    #[default]
    Orange,
    Red,
    Purple,
    Blue,
    Yellow,
    Green,
    Gray,
}

impl FlagColor {
    pub const ALL: [Self; 7] = [
        Self::Orange,
        Self::Red,
        Self::Purple,
        Self::Blue,
        Self::Yellow,
        Self::Green,
        Self::Gray,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Orange => "Orange",
            Self::Red => "Red",
            Self::Purple => "Purple",
            Self::Blue => "Blue",
            Self::Yellow => "Yellow",
            Self::Green => "Green",
            Self::Gray => "Gray",
        }
    }

    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.name() == name)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Addr {
    pub name: Option<String>,
    pub email: String,
}

impl std::fmt::Display for Addr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.name {
            Some(n) if !n.is_empty() => {
                let needs_quotes = n.contains(|c: char| ",;:<>@\"()[]\\".contains(c));
                if needs_quotes {
                    write!(f, "\"{}\" <{}>", n.replace('\\', "\\\\").replace('"', "\\\""), self.email)
                } else {
                    write!(f, "{n} <{}>", self.email)
                }
            }
            _ => f.write_str(&self.email),
        }
    }
}

/// A sent action belongs to the source account even if another identity sends it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SentAction { Reply = 1, Forward = 2 }

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MessageOrigin {
    pub account: String,
    pub message_id: String,
    pub action: SentAction,
}

impl MessageOrigin {
    pub(crate) fn from_message(account: &str, raw: &[u8], action: SentAction) -> Option<Self> {
        let msg = MessageParser::default().parse_headers(raw)?;
        Some(Self { account: account.into(), message_id: msg.message_id()?.to_owned(), action })
    }
}

/// Identity of a stored draft across index rebuilds.
#[derive(Clone, Debug)]
pub struct DraftSource {
    pub account: String,
    pub message_id: Option<String>,
    pub digest: String,
}

/// X-Priority / Importance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(i8)]
pub enum Priority {
    Low = -1,
    #[default]
    Normal = 0,
    High = 1,
}

impl Priority {
    pub fn of(raw: &[u8]) -> Self {
        let Some(m) = MessageParser::default().parse_headers(raw) else { return Self::Normal };
        Self::from_message(&m)
    }

    pub(crate) fn from_message(m: &mail_parser::Message<'_>) -> Self {
        Self::from_fields(m.header_raw("X-Priority"), m.header_raw("Importance"), m.header_raw("Priority"))
    }

    pub(crate) fn from_fields(x: Option<&str>, importance: Option<&str>, priority: Option<&str>) -> Self {
        let x = x.and_then(|v| v.trim_start().chars().next());
        let level = importance.or(priority).unwrap_or_default().trim();
        if matches!(x, Some('1' | '2')) || level.eq_ignore_ascii_case("high") || level.eq_ignore_ascii_case("urgent") {
            Self::High
        } else if matches!(x, Some('4' | '5')) || level.eq_ignore_ascii_case("low") || level.eq_ignore_ascii_case("non-urgent") {
            Self::Low
        } else {
            Self::Normal
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::High => "high",
            Self::Low => "low",
        }
    }
}

pub(crate) const SEND_AT_HEADER: &str = "X-Thurn-Send-At";

pub(crate) const SECURITY_HEADER: &str = "X-Thurn-Security";

pub(crate) const DRAFT_REVIEW_NOTICE: &str = "Needs review. Check signing and encryption before scheduling this draft again.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DraftSchedule {
    Scheduled(i64),
    NeedsReview,
    Submitting,
    Accepted,
    Uncertain,
}

impl DraftSchedule {
    pub fn notice(self) -> Option<&'static str> {
        match self {
            Self::Scheduled(_) => None,
            Self::NeedsReview => Some(DRAFT_REVIEW_NOTICE),
            Self::Submitting => Some("Submission in progress. Editing is unavailable."),
            Self::Accepted => Some("Sent. Draft cleanup is pending."),
            Self::Uncertain => Some("Delivery is uncertain. Check Sent and the outgoing server before sending another copy."),
        }
    }
}

pub fn draft_schedule(raw: &[u8]) -> Option<DraftSchedule> {
    let msg = MessageParser::default().parse_headers(raw)?;
    let at = msg.header_raw(SEND_AT_HEADER)?.trim().parse().ok()?;
    if msg.header_raw(SECURITY_HEADER).is_some_and(|s| !s.trim().is_empty()) {
        Some(DraftSchedule::Scheduled(at))
    } else {
        Some(DraftSchedule::NeedsReview)
    }
}

pub(crate) fn addr_from(a: &mail_parser::Addr) -> Option<Addr> {
    let email = a.address()?.trim().to_string();
    if !email.contains('@') || email.chars().any(char::is_control) {
        return None;
    }
    Some(Addr { name: a.name().map(|n| single_line(n.trim())).filter(|n| !n.is_empty()), email })
}

pub(crate) fn single_line(value: &str) -> String {
    value.replace(char::is_control, " ")
}

pub(crate) fn addrs(a: Option<&mail_parser::Address>) -> Vec<Addr> {
    a.map(|a| a.iter().filter_map(addr_from).collect()).unwrap_or_default()
}

/// Accept both bare mailboxes and display-name addresses.
pub fn parse_addrs(s: &str) -> Vec<Addr> {
    if s.trim().is_empty() {
        return vec![];
    }
    let raw = format!("To: {}\r\n\r\n", s.trim());
    MessageParser::default().parse_headers(raw.as_bytes()).map(|m| addrs(m.to())).unwrap_or_default()
}

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Trash,
    Archive,
    Junk,
    Folder(String),
    /// Permanently delete a superseded message, including a draft outside Trash.
    Delete,
}

impl Target {
    pub(crate) fn moved_to(&self, name: &str) -> String {
        match self {
            Self::Trash => "moved to Trash".into(),
            Self::Junk => "moved to Spam".into(),
            Self::Archive => "archived".into(),
            Self::Delete => "deleted".into(),
            Self::Folder(_) => format!("moved to {name}"),
        }
    }
}

#[derive(Clone, Debug)]
pub enum FolderOp {
    /// An absent parent creates a top-level folder.
    Create { parent: Option<String>, name: String },
    /// Change only the final path component, preserving the parent folder.
    Rename { folder: String, name: String },
    Delete { folder: String },
    /// Permanently delete all messages in Trash or Junk.
    Empty { folder: String },
}

/// Graph keeps one last action, so a forward hides an earlier reply.
pub(crate) fn graph_verb(flags: u8) -> u8 {
    if flags & FORWARDED != 0 { flags & !ANSWERED } else { flags }
}
