//! Results of message checks and the sender history they use.
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tone {
    Good,
    Warn,
    Bad,
}

/// One finding, for display next to the signature lines.
#[derive(Clone, Debug, PartialEq)]
pub struct Finding {
    pub tone: Tone,
    pub bogofilter_spam: bool,
    pub text: String,
    /// Severity ranges from 0 (informational or verified) to 3 (failed or dangerous), with 1 for
    /// notices and 2 for suspicion.
    pub level: u8,
}

impl Finding {
    pub fn is_malware(&self) -> bool {
        self.text.starts_with("Virus found: ")
    }

    pub(crate) fn from_cache(tag: &str, text: &str) -> Self {
        if let Some(level) = tag.strip_suffix(":bogofilter") {
            return Self { bogofilter_spam: true, ..found(level.parse().unwrap_or(2), text.into()) };
        }
        // Older caches stored severity and the displayed sentence only.
        let level = tag.parse().unwrap_or(1);
        if level == 2
            && let Some(score) = text.strip_prefix("The spam filter thinks this is spam (bogofilter").and_then(|s| s.strip_suffix(')'))
        {
            return spam_finding(score.strip_prefix(", ").and_then(|s| s.parse().ok()));
        }
        let text = if let Some(domain) = text.strip_prefix("Your mail server couldn't confirm this email really came from ") {
            format!("{UNCONFIRMED}{domain}")
        } else if let Some(attachment) = text.strip_prefix("The attachment ") {
            let old_name = attachment.strip_suffix(" contains macros (programs inside an Office file)")
                .or_else(|| attachment.strip_suffix(" is a disk image, often used to sneak in programs"))
                .or_else(|| attachment.strip_suffix(" is a program or script"))
                .or_else(|| attachment.strip_suffix(", which can run as a program")?.rsplit_once(" pretends to be a .").map(|(name, _)| name));
            match old_name.and_then(attachment_finding) {
                Some(finding) => finding.text,
                None => text.into(),
            }
        } else {
            text.into()
        };
        found(level, text)
    }
}

pub fn finding(level: u8, text: String) -> Finding {
    found(level, text)
}

pub(crate) fn found(level: u8, text: String) -> Finding {
    let tone = match level {
        0 => Tone::Good,
        1 | 2 => Tone::Warn,
        _ => Tone::Bad,
    };
    Finding { tone, text, level, bogofilter_spam: false }
}

/// Highest finding severity for display and search.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub findings: Vec<Finding>,
    pub level: u8,
    /// First message from this sender, or from anyone at their domain.
    pub new_sender: bool,
}

// Existing caches store only the level and sentence for these findings.
// Keep the prefixes shared with authentication() so cached and fresh mail
// follow the same display rules without rechecking a whole mailbox.
pub(crate) const DMARC_PASS: &str = "Sender verified by your server (DMARC pass for ";

pub(crate) const DMARC_FAILURE: &str = "This email failed the sender check (DMARC)";

pub(crate) const UNCONFIRMED: &str = "Your mail server couldn't verify the sender domain ";

pub(crate) const FIRST_CONTACT: &str = "This is the first email from ";

/// Presentation only. Never use these cached descriptions to authorize an action.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SenderNotice<'a> {
    FirstContact(&'a str),
    Unconfirmed(&'a str),
    Failed,
}

impl Finding {
    pub fn sender_notice(&self) -> Option<SenderNotice<'_>> {
        match self.level {
            3 if self.text.starts_with(DMARC_FAILURE) => Some(SenderNotice::Failed),
            1 | 2 => self.text.strip_prefix(FIRST_CONTACT).map(SenderNotice::FirstContact)
                .or_else(|| self.text.strip_prefix(UNCONFIRMED).map(SenderNotice::Unconfirmed)),
            _ => None,
        }
    }
}

impl Report {
    /// A trusted pass is silent. A failed or unconfirmed check has its own
    /// warning. A DKIM, SPF or Microsoft result alone isn't a DMARC pass.
    pub fn needs_dmarc_notice(&self) -> bool {
        !self.findings.iter().any(|f| (f.level == 0 && f.text.starts_with(DMARC_PASS))
            || matches!(f.sender_notice(), Some(SenderNotice::Unconfirmed(_) | SenderNotice::Failed)))
    }
}

/// Local message history used to evaluate senders.
#[derive(Default)]
pub struct History {
    pub(crate) indexed: bool,
    /// Known recipient addresses grouped by lowercase display name.
    pub names: HashMap<String, Vec<String>>,
    /// Sites (example.com) you correspond with.
    pub sites: HashSet<String>,
    /// Addresses you've written to.
    pub written: HashSet<String>,
}

impl History {
    /// Resolve only the relationships needed by each message from SQLite.
    pub fn database() -> Self { Self { indexed: true, ..Self::default() } }

    pub fn from_contacts(contacts: &[super::contact::Contact]) -> Self {
        let mut h = History::default();
        for c in contacts {
            let email = c.email.to_ascii_lowercase();
            if !c.members.is_empty() {
                continue;
            }
            // Address-book membership counts as an established sender relationship.
            if c.sent > 0 || c.in_book {
                h.written.insert(email.clone());
                if let Some(n) = &c.name {
                    h.names.entry(n.trim().to_lowercase()).or_default().push(email.clone());
                }
            }
            if (c.sent > 0 || c.in_book || c.received >= 5)
                && let Some((_, d)) = email.rsplit_once('@') {
                    h.sites.insert(site(d));
                }
        }
        h
    }
}

/// example.com from mail.example.com (and example.co.uk from x.example.co.uk).
pub fn site(domain: &str) -> String {
    let d = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    let labels: Vec<&str> = d.split('.').collect();
    let n = labels.len();
    let take = if n >= 3 && labels[n - 2].len() <= 3 && labels[n - 1].len() == 2 { 3 } else { 2 };
    labels[n.saturating_sub(take)..].join(".")
}

/// The part that names the site: "paypal" of paypal.co.uk.
pub(crate) fn label(site: &str) -> &str {
    site.split('.').next().unwrap_or(site)
}

/// Letters that look alike, folded together (rn→m, 0→o, Cyrillic а→a…).
pub(crate) fn skeleton(s: &str) -> String {
    let mut out = String::new();
    for c in s.to_lowercase().chars() {
        out.push(match c {
            '0' => 'o',
            '1' | 'i' | '|' => 'l',
            '5' => 's',
            'а' => 'a',
            'е' => 'e',
            'о' | 'ο' => 'o',
            'р' | 'ρ' => 'p',
            'с' => 'c',
            'х' => 'x',
            'у' => 'y',
            'і' | 'ι' => 'l',
            'ѕ' => 's',
            'ԁ' => 'd',
            'ɡ' => 'g',
            c => c,
        });
    }
    out.replace("rn", "m").replace("vv", "w").replace("cl", "d").replace('-', "")
}

pub(crate) const RISKY: &[&str] = &[
    "exe", "scr", "com", "pif", "bat", "cmd", "vbs", "vbe", "js", "jse", "wsf", "wsh", "hta", "msi", "msp", "jar", "ps1", "psm1",
    "lnk", "reg", "cpl", "iso", "img", "vhd", "vhdx", "html", "htm", "shtml", "svg", "docm", "xlsm", "pptm", "dotm", "xlam",
    "one", "chm",
];

pub(crate) fn attachment_finding(name: &str) -> Option<Finding> {
    let lower = name.to_lowercase();
    let parts: Vec<&str> = lower.rsplit('.').collect();
    let ext = parts.first().copied().unwrap_or("");
    if parts.len() >= 3 && RISKY.contains(&ext) && ["pdf", "doc", "docx", "xls", "xlsx", "jpg", "png", "txt", "zip"].contains(&parts[1]) {
        Some(found(3, format!("The filename {name} ends in .{ext}. The .{} before it is part of the name.", parts[1])))
    } else if RISKY.contains(&ext) {
        let what = match ext {
            "html" | "htm" | "shtml" | "svg" => "can show a fake sign-in page",
            "docm" | "xlsm" | "pptm" | "dotm" | "xlam" => "has a file type that can contain macros",
            "iso" | "img" | "vhd" | "vhdx" => "has a disk image extension and may contain programs",
            _ => "has a potentially unsafe file extension",
        };
        Some(found(2, format!("The attachment {name} {what}")))
    } else {
        None
    }
}

pub(crate) const AUTH_VERSION: i64 = 3;

pub(crate) const AUTH_CONFLICT: &str = "Your server reported conflicting authentication results.";

/// Index into Message::attachments(), bound to the exact bytes by the scan
/// digest. Resolve names at display time so decrypted filenames stay out of SQLite.
#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Detection {
    pub index: usize,
    pub signature: String,
}

pub(crate) fn spam_finding(score: Option<f64>) -> Finding {
    let mut text = String::from("Bogofilter marked this message as spam.");
    if let Some(score) = score.filter(|s| s.is_finite()) {
        text.push_str(&format!(" Score: {score:.2}"));
    }
    Finding { bogofilter_spam: true, ..finding(2, text) }
}
