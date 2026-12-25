//! Address book contents: people, lists, recipients and names.
pub mod changes;
use crate::{Paths, addressbook::{self as ab, Book, Entry}, compose::Addr, config::Config, contacts::Contact, store::Store};
use std::collections::{HashMap, HashSet};
use thurn_ical::vcard::Card;

/// A position in the loaded entries or collected addresses.
#[derive(Clone, Copy)]
pub enum Item {
    Card(usize),
    Collected(usize),
}

/// Collected addresses shown at most (search finds the rest).
pub const MAX_COLLECTED: usize = 1000;

/// Books, cards by name, and the addresses in your mail that match `query`.
pub fn read(paths: &Paths, cfg: &Config, query: &str) -> anyhow::Result<(Vec<Book>, Vec<Entry>, Vec<Contact>)> {
    let timer = crate::profile::Timer::start();
    let store = Store::open_reader(paths)?;
    let books = ab::books(&store, cfg)?;
    let mut entries = ab::entries(&store, &books)?;
    entries.sort_by_key(|e| (e.card.name().to_lowercase(), e.id));
    timer.record("gtk_load_contacts", entries.len());
    let collected = store.collected_contacts(query, MAX_COLLECTED + 1)?;
    Ok((books, entries, collected))
}

pub fn member_label(card: &Card) -> String {
    let name = card.name().replace(['\r', '\n'], " ");
    match card.emails().first() {
        Some((_, email)) if !email.is_empty() => Addr { name: Some(name), email: email.clone() }.to_string(),
        _ => name,
    }
}

#[derive(Default)]
pub struct MemberIndex {
    // An ambiguous name or shared address must not silently pick the first card.
    keys: HashMap<String, Option<usize>>,
    people: Vec<(String, String)>,
    missing: HashSet<String>,
}

#[derive(Default)]
pub struct Review {
    pub ids: Vec<String>,
    pub matched: Vec<String>,
    pub duplicates: usize,
    pub unresolved: Vec<String>,
    pub missing: usize,
}

impl Review {
    pub fn validated(self) -> Result<Vec<String>, String> {
        if let Some(first) = self.unresolved.first() {
            return Err(format!("Check “{first}”. Use a unique name or email from this address book."));
        }
        Ok(self.ids)
    }
}

impl Review {
    /// Matches, and what needs attention, for display below the list.
    pub fn summary(&self) -> String {
        let mut text = format!("{} matched", self.matched.len());
        if self.duplicates > 0 { text += &format!(" · {} skipped", counted(self.duplicates, "duplicate")); }
        if self.missing > 0 { text += &format!(" · {} kept by ID", counted(self.missing, "unavailable member")); }
        if !self.unresolved.is_empty() {
            text += &format!("\nCheck {} · {}", counted(self.unresolved.len(), "unmatched or ambiguous member"), self.unresolved.iter().take(3).cloned().collect::<Vec<_>>().join(", "));
        }
        if !self.matched.is_empty() {
            text += &format!("\n{}", self.matched.iter().take(3).cloned().collect::<Vec<_>>().join(" · "));
            if self.matched.len() > 3 { text += " …"; }
        }
        text
    }
}

impl MemberIndex {
    pub fn new(book: i64, entries: &[Entry], original: &[String]) -> Self {
        let mut me = Self { missing: original.iter().cloned().collect(), ..Self::default() };
        for e in entries.iter().filter(|e| e.book == book && !e.card.is_group()) {
            let uid = e.card.uid();
            if uid.is_empty() { continue; }
            me.missing.remove(&uid);
            let i = me.people.len();
            let label = member_label(&e.card);
            for key in e.card.emails().into_iter().map(|(_, email)| email).chain([e.card.name(), label.clone()]) {
                if key.trim().is_empty() { continue; }
                let entry = me.keys.entry(key.trim().to_lowercase()).or_insert(Some(i));
                if *entry != Some(i) { *entry = None; }
            }
            me.people.push((uid, label));
        }
        me
    }

    pub fn matches(&self, token: &str) -> Vec<String> {
        let q = token.to_lowercase();
        if q.chars().count() < 2 { return vec![]; }
        self.people.iter().filter(|(_, label)| label.to_lowercase().contains(&q))
            .take(8).map(|(_, label)| label.clone()).collect()
    }

    pub fn review(&self, text: &str) -> Review {
        let mut result = Review::default();
        let mut seen = HashSet::new();
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let key = line.to_lowercase();
            let item = self.keys.get(&key).copied().unwrap_or_else(|| {
                let parsed = crate::compose::parse_addrs(line);
                let [addr] = parsed.as_slice() else { return None };
                *self.keys.get(&addr.email.to_lowercase())?
            });
            let (uid, name) = if self.missing.contains(line) {
                (line, None)
            } else if let Some(i) = item {
                let (uid, label) = &self.people[i];
                (uid.as_str(), Some(label))
            } else {
                result.unresolved.push(line.to_string());
                continue;
            };
            if seen.insert(uid.to_owned()) {
                result.ids.push(uid.to_string());
                if let Some(label) = name { result.matched.push(label.clone()); }
                else { result.missing += 1; }
            } else { result.duplicates += 1; }
        }
        result
    }
}

#[derive(Default)]
pub struct Recipients {
    pub addresses: Vec<Addr>,
    pub missing: usize,
    pub duplicates: usize,
    pub lists: Vec<String>,
}

impl Recipients {
    /// What to confirm before writing to several people.
    pub fn describe(&self, selected: usize) -> String {
        let mut detail = format!("{selected} selected · Addresses will be visible to everyone in To.");
        if !self.lists.is_empty() { detail += &format!("\nLists · {}", self.lists.join(", ")); }
        if self.missing > 0 { detail += &format!("\nMissing contact or email address · {} skipped", self.missing); }
        if self.duplicates > 0 { detail += &format!("\nDuplicate addresses skipped · {}", self.duplicates); }
        for address in self.addresses.iter().take(6) { detail += &format!("\n{address}"); }
        if self.addresses.len() > 6 { detail += &format!("\n… and {} more", self.addresses.len()-6); }
        detail
    }
}

pub fn counted(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

#[test]
fn list_members_match_only_in_the_destination_and_reject_ambiguity() {
    let entries: Vec<_> = [(1,"a","alice"),(1,"b","bob"),(2,"x","alice")].into_iter().enumerate()
        .map(|(i,(book, uid, address))| {
            let mut card = Card::new(uid, "Shared Name");
            card.set_list("EMAIL", &[(vec![], format!("{address}@example.org"))]);
            Entry { id:i as i64, book, card, etag:String::new(), url:String::new() }
        }).collect();
    let index = MemberIndex::new(1, &entries, &[]);
    let review = index.review("Alice@example.org\nShared Name <alice@example.org>\nShared Name\nunknown\nbob@example.org");
    assert_eq!((review.duplicates, review.unresolved.len()), (1,2));
    assert_eq!(review.ids, ["a","b"]);
    assert!(review.validated().is_err());
    assert_eq!(MemberIndex::new(2, &entries, &[]).review("shared name").validated().unwrap(), ["x"]);
}

/// Each address once, with lists replaced by their members.
pub fn recipients(items: &[Item], entries: &[Entry], collected: &[Contact]) -> Recipients {
    let mut out = Recipients::default();
    let mut seen = HashSet::new();
    let mut directory = None;
    let mut add = |a: Option<Addr>| {
        let Some(a) = a.filter(|a| !a.email.trim().is_empty()) else { out.missing += 1; return };
        if seen.insert(a.email.trim().to_lowercase()) { out.addresses.push(a); }
        else { out.duplicates += 1; }
    };
    let primary = |e: &Entry| Some(Addr { name: Some(e.card.name()), email: e.card.emails().first()?.1.clone() });
    for item in items {
        match *item {
            Item::Collected(i) => add(collected.get(i).map(Contact::addr)),
            Item::Card(i) => {
                let Some(e) = entries.get(i) else { continue };
                if !e.card.is_group() { add(primary(e)); continue; }
                out.lists.push(e.card.name());
                let by_uid = directory.get_or_insert_with(|| entries.iter().filter(|e| !e.card.is_group())
                    .map(|e| ((e.book, e.card.uid()), e)).collect::<HashMap<_, _>>());
                for uid in e.card.members() { add(by_uid.get(&(e.book, uid)).and_then(|entry| primary(entry))); }
            }
        }
    }
    out
}

pub fn displayed_name_parts(card: &Card) -> [String; 5] {
    let mut parts = card.name_parts();
    if parts.iter().all(|p| p.is_empty()) && !card.is_company() {
        // Fall back to the display name when a card lacks a structured name.
        let n = card.name();
        let mut w: Vec<&str> = n.split_whitespace().collect();
        if let Some(last) = (w.len() > 1).then(|| w.pop()).flatten() {
            parts[3] = last.to_string();
        }
        parts[1] = w.join(" ");
    }
    parts
}

pub fn store_name(card: &mut Card, parts: &[String; 5], company: &str, department: &str, is_company: bool) {
    let name_changed = parts != &displayed_name_parts(card)
        || is_company != card.is_company()
        || (is_company && company != card.company().0)
        || card.text("FN").is_empty();
    card.set_company(company, department);
    card.set_is_company(is_company);
    if name_changed {
        card.set_name_parts(parts);
    }
}

#[test]
fn preserves_and_removes_unresolved_members_by_uid() {
    let book = Book { id: 1, account: "test".into(), url: String::new(), name: "Contacts".into() };
    let original = vec!["missing-a".into(), "missing-b".into()];
    let index = MemberIndex::new(book.id, &[], &original);
    assert_eq!(index.review("missing-b").validated().unwrap(), ["missing-b"]);
    assert!(index.review("unknown").validated().is_err());
}

#[test]
fn unrelated_edits_preserve_a_custom_formatted_name() {
    let mut card = Card::new("uid", "Alice Doe");
    let mut parts = ["", "Alice", "", "Doe", ""].map(str::to_string);
    card.set_name_parts(&parts);
    card.set_text("FN", "Doe, Alice");
    store_name(&mut card, &parts, "Example", "Sales", false);
    assert_eq!(card.text("FN"), "Doe, Alice");

    parts[1] = "Alex".into();
    store_name(&mut card, &parts, "Example", "Sales", false);
    assert_eq!(card.text("FN"), "Alex Doe");
}
