//! Rank address suggestions from address books and previous recipients using local
//! message history. Sender-only addresses inform message checks but are excluded from
//! completion.

use crate::Paths;
use crate::checks::History;
use crate::compose::Addr;
use crate::config::Config;
use crate::store::Store;
use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};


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
    #[cfg(test)]
    fn score(&self, now: i64) -> f64 {
        let years = ((now - self.last).max(0) as f64) / (365.0 * 86_400.0);
        self.score_base() / (1.0 + years)
    }

    pub(crate) fn score_base(&self) -> f64 {
        let base = self.sent as f64 * 10.0 + (self.received as f64).ln_1p() + if self.in_book { 15.0 } else { 0.0 };
        let base = if self.automated() { base / 50.0 } else { base };
        base
    }
}

/// A shared query handle. History lives in SQLite, not in a process-wide snapshot.
#[derive(Clone, Default)]
pub struct Book(Arc<BookInner>);

#[derive(Default)]
struct BookInner {
    build: Mutex<()>,
    paths: Mutex<Option<Paths>>,
    ready: AtomicBool,
    invalidated: AtomicBool,
}

#[derive(Default)]
pub(crate) struct Directory {
    pub(crate) people: Vec<Addr>,
    pub(crate) groups: Vec<Contact>,
}

impl Book {
    pub fn ready(&self) -> bool { self.0.ready.load(Ordering::Acquire) }

    pub fn history(&self) -> Arc<History> { Arc::new(History::database()) }

    /// Query on a worker thread. Only the requested results leave SQLite.
    pub fn query(&self, typed: &str, limit: usize) -> Result<Vec<Contact>> {
        let paths = self.0.paths.lock().unwrap().clone();
        if !self.ready() { return Ok(vec![]); }
        match paths {
            Some(paths) => Store::open_reader(&paths)?.suggest_contacts(typed, limit),
            None => Ok(vec![]),
        }
    }

    pub fn reload(&self, paths: &Paths) -> std::sync::mpsc::Receiver<()> {
        *self.0.paths.lock().unwrap() = Some(paths.clone());
        self.0.invalidated.store(true, Ordering::Release);
        let (paths, book) = (paths.clone(), self.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            match Store::open(&paths).and_then(|store| book.refresh(&store, &paths)) {
                Ok(_) => { let _ = tx.send(()); }
                Err(e) => log::warn!("address completion: {e:#}"),
            }
        });
        rx
    }

    pub(crate) fn refresh(&self, store: &Store, paths: &Paths) -> Result<(Config, Arc<History>)> {
        let _guard = self.0.build.lock().unwrap();
        *self.0.paths.lock().unwrap() = Some(paths.clone());
        let cfg = Config::existing(&paths.config_file)?;
        let force = self.0.invalidated.swap(false, Ordering::AcqRel);
        if let Err(e) = store.refresh_contacts(&cfg, force) {
            self.0.invalidated.store(true, Ordering::Release);
            return Err(e);
        }
        self.0.ready.store(true, Ordering::Release);
        Ok((cfg, self.history()))
    }
}

/// An explicit full listing for CLI export; interactive consumers use bounded queries.
pub fn load(store: &Store, cfg: &Config) -> Result<Vec<Contact>> {
    store.refresh_contacts(cfg, false)?;
    store.all_contacts()
}

impl Directory {
    pub(crate) fn read(store: &Store, cfg: &Config) -> Result<Self> {
        let mut directory = Self::default();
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
                directory.people.push(Addr {
                    name: (!name.is_empty() && name != email).then(|| name.clone()),
                    email,
                });
            }
        }
        let now = jiff::Timestamp::now().as_second();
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
                directory.groups.push(Contact {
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
        Ok(directory)
    }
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

    #[test]
    fn shared_handle_queries_current_database() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = crate::Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().join("data") };
        std::fs::write(&paths.config_file, "")?;
        let store = Store::open(&paths)?;
        let sent = store.upsert_folder("test", "Sent", None, Some("sent"), true)?;
        let book = Book::default();
        book.refresh(&store, &paths)?;
        assert!(book.ready());
        let raw = b"From: sender@example.org\r\nTo: Friend <friend@example.org>\r\n\r\n";
        store.insert_headers(sent, &[crate::store::parse_header(1, raw, Some(100), raw.len() as u32, 0)])?;
        book.refresh(&store, &paths)?;
        assert_eq!(book.query("friend", 8)?.len(), 1);
        assert!(book.query("sender", 8)?.is_empty());
        assert!(book.history().written.is_empty(), "no resident history sets");
        store.forget_addresses(&["friend@example.org".into()])?;
        assert!(book.query("friend", 8)?.is_empty());
        Ok(())
    }

    fn c(name: &str, email: &str, sent: u32, received: u32, last: i64) -> Contact {
        Contact { name: (!name.is_empty()).then(|| name.into()), email: email.into(), sent, received, last, in_book: false, members: vec![], forgotten: false, last_sent: last }
    }

    #[test]
    fn matches_word_starts_and_ranks() {
        let now = jiff::Timestamp::now().as_second();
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

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
#[path = "contacts_performance.rs"]
mod performance;
