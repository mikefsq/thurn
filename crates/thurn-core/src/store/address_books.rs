//! Cached address books as cards.
use super::Store;
use crate::config::{Config, LOCAL_PIM, endpoints::contact_accounts};
use crate::model::{contact::{Book, Contact, Directory, Entry}, mail::Addr};
use anyhow::Result;

pub fn books(store: &Store, cfg: &Config) -> Result<Vec<Book>> {
    let enabled = contact_accounts(cfg);
    let mut books: Vec<_> = store.books()?.into_iter().filter(|b| b.account == LOCAL_PIM || enabled.iter().any(|a| a.name == b.account)).map(|b| Book { id: b.id, account: b.account, url: b.url, name: b.name }).collect();
    books.sort_by_key(|b| b.account == LOCAL_PIM);
    Ok(books)
}

pub fn entries(store: &Store, books: &[Book]) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for book in books {
        entries.extend(store.cards(Some(book.id))?.into_iter().filter_map(|r| Some(Entry {
            id: r.id, book: r.collection, url: r.url, etag: r.etag, card: thurn_ical::vcard::parse(&r.data)?,
        })));
    }
    Ok(entries)
}

/// Read all saved address books for the contact index.
pub(super) fn directory(store: &Store, cfg: &Config) -> Result<Directory> {
    let mut directory = Directory::default();
    let entries = entries(store, &books(store, cfg)?)?;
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
