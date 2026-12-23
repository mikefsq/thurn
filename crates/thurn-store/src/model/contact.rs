//! Address book rows and people known from mail.
use super::mail::Addr;
use thurn_ical::vcard::Card;

#[derive(Clone, Debug, PartialEq)]
pub struct Contact {
    pub name: Option<String>,
    pub email: String,
    pub sent: u32,
    pub received: u32,
    /// Most recent message either way (unix time).
    pub last: i64,
    /// In one of your address books.
    pub in_book: bool,
    /// A group from an address book: its members (`email` is empty).
    pub members: Vec<Addr>,
    /// Hide from completion until the next outgoing message. Retain history for sender checks.
    pub forgotten: bool,
    /// Most recent message you sent them.
    pub last_sent: i64,
}

impl Contact {
    pub fn addr(&self) -> Addr {
        Addr { name: self.name.clone(), email: self.email.clone() }
    }

    /// Completion and Collected Addresses include saved contacts and outgoing recipients the user
    /// has kept.
    pub fn offered(&self) -> bool {
        self.in_book || (self.sent > 0 && !self.forgotten && !self.email.is_empty())
    }

    /// What goes into an address field: the address, or a group's members.
    pub fn insert_text(&self) -> String {
        if self.members.is_empty() {
            self.addr().to_string()
        } else {
            self.members.iter().map(Addr::to_string).collect::<Vec<_>>().join(", ")
        }
    }

    pub fn label(&self) -> String {
        if self.members.is_empty() {
            self.addr().to_string()
        } else {
            format!("{} ({} people)", self.name.as_deref().unwrap_or(""), self.members.len())
        }
    }

    pub(crate) fn automated(&self) -> bool {
        let e = self.email.to_ascii_lowercase();
        ["noreply", "no-reply", "no_reply", "donotreply", "do-not-reply", "notification", "mailer-daemon", "bounce"]
            .iter()
            .any(|p| e.contains(p))
    }

    /// Rank prior recipients and recent correspondents above automated senders.
    #[cfg(test)]
    pub(crate) fn score(&self, now: i64) -> f64 {
        let years = ((now - self.last).max(0) as f64) / (365.0 * 86_400.0);
        self.score_base() / (1.0 + years)
    }

    pub(crate) fn score_base(&self) -> f64 {
        let base = self.sent as f64 * 10.0 + (self.received as f64).ln_1p() + if self.in_book { 15.0 } else { 0.0 };
        if self.automated() { base / 50.0 } else { base }
    }
}

#[derive(Default)]
pub(crate) struct Directory {
    pub(crate) people: Vec<Addr>,
    pub(crate) groups: Vec<Contact>,
}

#[derive(Clone, Debug)]
pub struct Book {
    pub id: i64,
    pub account: String,
    pub url: String,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub id: i64,
    pub book: i64,
    pub url: String,
    pub etag: String,
    pub card: Card,
}
