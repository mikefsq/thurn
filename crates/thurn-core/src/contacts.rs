//! Rank address suggestions from address books and previous recipients using local
//! message history. Sender-only addresses inform message checks but are excluded from
//! completion.

pub use crate::model::contact::Contact;
use crate::Paths;
use crate::checks::History;
use crate::config::Config;
use crate::store::Store;
use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};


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
