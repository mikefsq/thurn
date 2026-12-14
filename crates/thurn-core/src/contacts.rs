//! Rank address suggestions from address books and previous recipients using local
//! message history. Sender-only addresses inform message checks but are excluded from
//! completion.

use crate::compose::Addr;
use crate::config::Config;
use crate::store::Store;
use anyhow::Result;
use std::collections::HashMap;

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

    fn automated(&self) -> bool {
        let e = self.email.to_ascii_lowercase();
        ["noreply", "no-reply", "no_reply", "donotreply", "do-not-reply", "notification", "mailer-daemon", "bounce"]
            .iter()
            .any(|p| e.contains(p))
    }

    /// Rank prior recipients and recent correspondents above automated senders.
    fn score(&self, now: i64) -> f64 {
        let years = ((now - self.last).max(0) as f64) / (365.0 * 86_400.0);
        let base = self.sent as f64 * 10.0 + (self.received as f64).ln_1p() + if self.in_book { 15.0 } else { 0.0 };
        let base = if self.automated() { base / 50.0 } else { base };
        base / (1.0 + years)
    }
}

/// Everyone in the index, except your own addresses.
pub fn load(store: &Store, cfg: &Config) -> Result<Vec<Contact>> {
    let mut by: HashMap<String, Contact> = HashMap::new();
    let mut add = |name: Option<String>, email: &str, sent: bool, date: i64, n: u32| {
        let email = email.trim();
        if !email.contains('@') || cfg.accounts.iter().any(|a| a.is_me(email)) {
            return;
        }
        let c = by.entry(email.to_ascii_lowercase()).or_insert_with(|| Contact {
            name: None,
            email: email.to_string(),
            sent: 0,
            received: 0,
            last: 0,
            in_book: false,
            members: vec![],
            forgotten: false,
            last_sent: 0,
        });
        if c.name.is_none() {
            c.name = name.filter(|n| !n.trim().is_empty() && !n.contains('@'));
        }
        if sent {
            c.sent += n;
            c.last_sent = c.last_sent.max(date);
        } else {
            c.received += n;
        }
        c.last = c.last.max(date);
    };
    for (name, email, count, last) in store.senders()? {
        add(Some(name), &email, false, last, count);
    }
    for (recipients, date) in store.sent_recipients()? {
        for a in crate::compose::parse_addrs(&recipients) {
            add(a.name, &a.email, true, date, 1);
        }
    }
    // Prefer names supplied by the address book over names from message headers.
    let entries = crate::addressbook::entries(store, &crate::addressbook::books(store, cfg)?)?;
    let mut groups = vec![];
    for e in &entries {
        if e.card.is_group() {
            groups.push(e);
            continue;
        }
        let name = e.card.name();
        for (_, email) in e.card.emails() {
            if !email.contains('@') {
                continue;
            }
            let c = by.entry(email.to_ascii_lowercase()).or_insert_with(|| Contact {
                name: None,
                email: email.clone(),
                sent: 0,
                received: 0,
                last: 0,
                in_book: false,
                members: vec![],
                forgotten: false,
                last_sent: 0,
            });
            c.in_book = true;
            if !name.is_empty() && name != email {
                c.name = Some(name.clone());
            }
        }
    }
    let forgotten = store.forgotten()?;
    for c in by.values_mut() {
        if let Some(at) = forgotten.get(&c.email.to_ascii_lowercase()) {
            c.forgotten = !c.in_book && c.last_sent <= *at;
        }
    }
    let now = chrono::Utc::now().timestamp();
    let mut out: Vec<Contact> = by.into_values().collect();
    for g in groups {
        let members: Vec<Addr> = g
            .card
            .members()
            .iter()
            .filter_map(|uid| entries.iter().find(|e| e.book == g.book && e.card.uid() == *uid))
            .filter_map(|m| {
                let email = m.card.emails().first()?.1.clone();
                let name = m.card.name();
                Some(Addr { name: (!name.is_empty() && name != email).then_some(name), email })
            })
            .collect();
        if !members.is_empty() {
            out.push(Contact {
                name: Some(g.card.name()),
                email: String::new(),
                sent: 0,
                received: 0,
                last: now,
                in_book: true,
                members,
                forgotten: false,
                last_sent: 0,
            });
        }
    }
    out.sort_by(|a, b| b.score(now).total_cmp(&a.score(now)));
    Ok(out)
}

/// Contacts for what's been typed: the start of any word of the name, of the
/// address, or of a part of it (after . _ - @). Best first.
pub fn complete<'a>(contacts: &'a [Contact], typed: &str, limit: usize) -> Vec<&'a Contact> {
    let q = typed.trim().to_lowercase();
    if q.chars().count() < 2 {
        return vec![];
    }
    let starts = |s: &str| {
        let s = s.to_lowercase();
        s.starts_with(&q) || s.split(|c: char| c.is_whitespace() || "._-@<>\"',".contains(c)).any(|w| w.starts_with(&q))
    };
    // Completion scores are already in descending order.
    contacts
        .iter()
        .filter(|c| c.offered() && ((!c.email.is_empty() && starts(&c.email)) || c.name.as_deref().is_some_and(starts)))
        .take(limit)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(name: &str, email: &str, sent: u32, received: u32, last: i64) -> Contact {
        Contact { name: (!name.is_empty()).then(|| name.into()), email: email.into(), sent, received, last, in_book: false, members: vec![], forgotten: false, last_sent: last }
    }

    #[test]
    fn matches_word_starts_and_ranks() {
        let now = chrono::Utc::now().timestamp();
        let mut v = vec![
            c("David Rowan", "david@north.example", 40, 200, now),
            c("Dave Notify", "noreply-notify@bank.example", 0, 5000, now),
            c("Davina Old", "davina@old.example", 2, 3, now - 10 * 365 * 86_400),
            c("Ann Lee", "ann.lee@example.com", 1, 1, now),
        ];
        v.sort_by(|a, b| b.score(now).total_cmp(&a.score(now)));
        let names = |q| complete(&v, q, 5).iter().map(|c| c.email.clone()).collect::<Vec<_>>();
        let d = names("da");
        assert_eq!(d[0], "david@north.example", "someone you write to comes first");
        assert!(!d.contains(&"noreply-notify@bank.example".to_string()), "people who only wrote to you aren't offered");
        assert_eq!(d.last().unwrap(), "davina@old.example", "old ones last");
        assert_eq!(names("row"), ["david@north.example"], "any word of the name");
        assert_eq!(names("lee"), ["ann.lee@example.com"], "part of the address");
        assert_eq!(names("nor"), ["david@north.example"], "the domain");
        assert!(names("d").is_empty(), "one letter is too little");
        v[0].forgotten = true;
        let after: Vec<&str> = complete(&v, "da", 5).iter().map(|c| c.email.as_str()).collect();
        assert!(!after.contains(&"david@north.example"), "forgotten ones aren't offered");
    }
}
