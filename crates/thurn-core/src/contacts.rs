//! Rank address suggestions from address books and previous recipients using local
//! message history. Sender-only addresses inform message checks but are excluded from
//! completion.

use crate::Paths;
use crate::checks::History;
use crate::compose::Addr;
use crate::config::Config;
use crate::store::{MailHistory, Store};
use anyhow::Result;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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

/// One snapshot for completion, interactive sender checks and background checks.
/// Only workers take the build lock. Readers can keep using the last complete
/// snapshot while a new one is being assembled.
#[derive(Clone, Default)]
pub struct Book(Arc<BookInner>);

#[derive(Default)]
struct BookInner {
    build: Mutex<Sources>,
    state: Mutex<BookState>,
}

#[derive(Default)]
struct Sources {
    mail: MailHistory,
    directory: Directory,
}

// Keep the addresses and expanded groups, never entire vCards or photos.
#[derive(Default)]
struct Directory {
    people: Vec<Addr>,
    groups: Vec<Contact>,
    forgotten: HashMap<String, i64>,
}

#[derive(Default)]
struct BookState {
    generation: u64,
    snapshot: Option<Snapshot>,
}

struct Snapshot {
    generation: u64,
    identities: Vec<String>,
    books: Vec<String>,
    built: Instant,
    directory_read: Instant,
    contacts: Arc<Vec<Contact>>,
    history: Arc<History>,
}

impl Book {
    pub fn get(&self) -> Option<Arc<Vec<Contact>>> {
        self.0.state.lock().unwrap().snapshot.as_ref().map(|s| s.contacts.clone())
    }

    pub fn history(&self) -> Arc<History> {
        self.0.state.lock().unwrap().snapshot.as_ref().map(|s| s.history.clone()).unwrap_or_default()
    }

    /// Rebuild after an address book edit, sync or account change. Callers
    /// that need to redraw can listen for completion on the returned channel.
    pub fn reload(&self, paths: &Paths) -> std::sync::mpsc::Receiver<()> {
        self.0.state.lock().unwrap().generation += 1;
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

    /// Called on worker threads. Read settings after acquiring the build lock
    /// so an older queued request cannot reinstall an outdated configuration.
    pub(crate) fn refresh(&self, store: &Store, paths: &Paths) -> Result<(Config, Arc<History>)> {
        let mut sources = self.0.build.lock().unwrap();
        loop {
            let generation = self.0.state.lock().unwrap().generation;
            let cfg = Config::load_for_setup(&paths.config_file)?;
            let identities: Vec<_> = cfg.accounts.iter().flat_map(|a| &a.identities).map(|i| i.address.clone()).collect();
            let books: Vec<_> = crate::addressbook::accounts(&cfg).into_iter().map(|a| a.name).collect();
            let mut directory_read = None;
            {
                let state = self.0.state.lock().unwrap();
                if state.generation != generation {
                    continue;
                }
                if let Some(s) = &state.snapshot {
                    // Coalesce arriving batches. Explicit address-book edits
                    // bypass the delay but can reuse the mail aggregates.
                    let age = s.built.elapsed();
                    if s.generation == generation && s.identities == identities && s.books == books
                        && s.directory_read.elapsed() < Duration::from_secs(3600)
                    {
                        if age < Duration::from_secs(60) {
                            return Ok((cfg, s.history.clone()));
                        }
                        directory_read = Some(s.directory_read);
                    }
                }
            }
            let start = Instant::now();
            let refresh_directory = directory_read.is_none();
            let directory_read = if let Some(when) = directory_read {
                when
            } else {
                sources.directory = Directory::read(store, &cfg)?;
                Instant::now()
            };
            if !sources.mail.refresh(store)? && !refresh_directory {
                let mut state = self.0.state.lock().unwrap();
                if state.generation != generation { continue; }
                let s = state.snapshot.as_mut().unwrap();
                s.built = Instant::now();
                return Ok((cfg, s.history.clone()));
            }
            let contacts = Arc::new(assemble(&cfg, &sources.mail, &sources.directory));
            let history = Arc::new(History::from_contacts(&contacts));
            let mut state = self.0.state.lock().unwrap();
            if state.generation != generation {
                continue;
            }
            let old = state.snapshot.replace(Snapshot {
                generation, identities, books, directory_read, built: Instant::now(), contacts, history: history.clone(),
            });
            drop(state);
            drop(old);
            log::debug!("Updated shared contact history in {:?}", start.elapsed());
            return Ok((cfg, history));
        }
    }
}

/// Everyone in the index, except your own addresses.
pub fn load(store: &Store, cfg: &Config) -> Result<Vec<Contact>> {
    let mut mail = MailHistory::default();
    mail.refresh(store)?;
    Ok(assemble(cfg, &mail, &Directory::read(store, cfg)?))
}

fn assemble(cfg: &Config, mail: &MailHistory, directory: &Directory) -> Vec<Contact> {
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
    for (name, email, sent, last, count) in mail.entries() {
        add(name, email, sent, last, count);
    }
    // Prefer names supplied by the address book over names from message headers.
    for addr in &directory.people {
        let email = &addr.email;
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
        if addr.name.is_some() {
            c.name.clone_from(&addr.name);
        }
    }
    for c in by.values_mut() {
        if let Some(at) = directory.forgotten.get(&c.email.to_ascii_lowercase()) {
            c.forgotten = !c.in_book && c.last_sent <= *at;
        }
    }
    let now = jiff::Timestamp::now().as_second();
    let mut out: Vec<Contact> = by.into_values().collect();
    out.extend(directory.groups.iter().cloned());
    out.sort_by(|a, b| b.score(now).total_cmp(&a.score(now)));
    out
}

impl Directory {
    fn read(store: &Store, cfg: &Config) -> Result<Self> {
        let mut directory = Self { forgotten: store.forgotten()?, ..Self::default() };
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
    fn completion_and_checks_share_history_until_mail_or_settings_change() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = crate::Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().join("data") };
        std::fs::write(&paths.config_file, "")?;
        let mut store = Store::open(&paths)?;
        let sent = store.upsert_folder("test", "Sent", None, Some("sent"), true)?;
        let book = Book::default();
        let checker = book.clone();
        let (_, first) = book.refresh(&store, &paths)?;
        let (_, again) = checker.refresh(&store, &paths)?;
        assert!(Arc::ptr_eq(&first, &again));
        assert!(Arc::ptr_eq(&first, &book.history()));

        let raw = b"From: sender@example.org\r\nTo: Friend <friend@example.org>\r\n\r\n";
        store.insert_headers(sent, &[crate::store::parse_header(1, raw, Some(100), raw.len() as u32, 0)])?;
        assert!(Arc::ptr_eq(&first, &checker.refresh(&store, &paths)?.1));
        book.0.state.lock().unwrap().snapshot.as_mut().unwrap().built -= Duration::from_secs(61);
        let (_, updated) = checker.refresh(&store, &paths)?;
        assert!(updated.written.contains("friend@example.org"));
        assert!(Arc::ptr_eq(&updated, &book.history()));
        assert_eq!(complete(&book.get().unwrap(), "friend", 8).len(), 1);

        store.forget_addresses(&["friend@example.org".into()])?;
        let ready = book.reload(&paths);
        let (_, forgotten) = checker.refresh(&store, &paths)?;
        ready.recv_timeout(Duration::from_secs(5))?;
        assert!(Arc::ptr_eq(&forgotten, &book.history()));
        assert!(forgotten.written.contains("friend@example.org"));
        assert!(complete(&book.get().unwrap(), "friend", 8).is_empty());

        std::fs::write(&paths.config_file, r#"[[account]]
name = "test"
identity = [{address = "friend@example.org"}]
imap = {host = "localhost", user = "test"}
auth = {method = "password", password_cmd = "false"}
"#)?;
        assert!(!checker.refresh(&store, &paths)?.1.written.contains("friend@example.org"));
        assert!(!book.history().written.contains("friend@example.org"));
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
