//! Address book operations shared by desktop and headless clients.
use super::*;
use crate::{App, config::Account, send::block_on, store::local_pim};

pub fn supports_lists(cfg: &Config, book: &Book) -> bool {
    cfg.pim_account(&book.account)
        .is_ok_and(|a| !ab::uses_graph(&a))
}

/// Prefer the current book, then the source account, then the first compatible book.
pub fn destination(
    cfg: &Config,
    books: &[Book],
    selected: Option<&Book>,
    account: Option<&str>,
    group: bool,
) -> Option<Book> {
    let accounts = ab::accounts(cfg);
    let eligible = |b: &&Book| {
        (b.account == crate::config::LOCAL_PIM || accounts.iter().any(|a| a.name == b.account))
            && (!group || supports_lists(cfg, b))
    };
    let mut books = books.iter().filter(eligible);
    books
        .clone()
        .find(|b| {
            selected.is_some_and(|s| b.id == s.id && b.account == s.account && b.url == s.url)
        })
        .or_else(|| books.clone().find(|b| Some(b.account.as_str()) == account))
        .or_else(|| books.next())
        .cloned()
}

pub fn new_card(group: bool, name: &str, email: &str) -> Card {
    let uid = ab::new_uid();
    let mut card = if group {
        Card::new_group(&uid, name)
    } else {
        Card::new(&uid, name)
    };
    if !email.is_empty() {
        card.set_list("EMAIL", &[(vec![], email.to_owned())]);
    }
    card
}

pub fn save(
    account: &Account,
    paths: &Paths,
    book: &Book,
    entry: Option<&Entry>,
    card: &Card,
) -> Result<String, String> {
    if account.name != book.account || entry.is_some_and(|e| e.book != book.id) {
        return Err("The address book changed. Reopen the contact.".into());
    }
    if card.is_group() && ab::uses_graph(account) {
        return Err("This account does not support contact lists.".into());
    }
    block_on(ab::save(account, paths, book, entry, card)).map_err(|e| format!("{e:#}"))
}
pub fn delete(account: &Account, paths: &Paths, entry: &Entry) -> Result<String, String> {
    block_on(ab::delete(account, paths, entry))
        .map(|_| format!("Deleted {}", entry.card.name()))
        .map_err(|e| format!("{e:#}"))
}
pub fn save_book(paths: &Paths, book: Option<&Book>, name: &str) -> Result<String, String> {
    match book {
        Some(book) => local_pim::rename_book(paths, book, name),
        None => local_pim::create_book(paths, name).map(drop),
    }
    .map_err(|e| format!("{e:#}"))?;
    Ok(format!("Saved {name} on this computer"))
}
pub fn delete_book(paths: &Paths, book: &Book) -> Result<String, String> {
    local_pim::delete_book(paths, book).map_err(|e| format!("{e:#}"))?;
    Ok(format!("Deleted {}", book.name))
}
pub fn import(
    paths: &Paths,
    cfg: &Config,
    plan: ab::CardImport,
    target: &str,
) -> Result<String, String> {
    block_on(plan.apply(paths, cfg))
        .map(|n| format!("Imported {n} into {target}"))
        .map_err(|e| format!("{e:#}"))
}
impl App {
    pub fn request_contact_sync(&self) -> Option<&'static str> {
        if ab::accounts(&self.cfg()).is_empty() {
            return None;
        }
        self.contact_sync.request();
        Some(if self.network.online() {
            "Syncing…"
        } else {
            "Offline · Sync will resume on reconnect"
        })
    }
}

pub fn collected(paths: &Paths, query: &str) -> anyhow::Result<Vec<Contact>> {
    Store::open_reader(paths)?.collected_contacts(query, MAX_COLLECTED + 1)
}

pub enum Removal {
    Card(usize),
    Forget(Vec<Contact>),
    None,
}

pub fn removal(
    items: &[Item],
    addresses: &[Contact],
) -> Result<Removal, (&'static str, &'static str)> {
    match items {
        [] => Ok(Removal::None),
        [Item::Card(i)] => Ok(Removal::Card(*i)),
        _ if items.iter().all(|i| matches!(i, Item::Card(_))) => {
            Err(("Delete contacts one at a time", ""))
        }
        _ => {
            let mut list = Vec::with_capacity(items.len());
            for item in items {
                let Item::Collected(i) = item else {
                    return Err((
                        "Select either contacts or collected addresses",
                        "Removing a collected address hides it from suggestions. Deleting a contact removes it from the address book.",
                    ));
                };
                let Some(contact) = addresses.get(*i) else {
                    return Ok(Removal::None);
                };
                list.push(contact.clone());
            }
            Ok(Removal::Forget(list))
        }
    }
}

impl App {
    pub fn forget_collected(&self, list: &[Contact]) -> anyhow::Result<Vec<String>> {
        let emails: Vec<_> = list.iter().map(|c| c.email.clone()).collect();
        self.store.forget_addresses(&emails)?;
        self.reload_contacts();
        Ok(emails)
    }
}

#[test]
fn stale_selection_cannot_delete_another_entry() {
    assert!(matches!(
        removal(&[Item::Collected(2)], &[]),
        Ok(Removal::None)
    ));
    assert!(removal(&[Item::Card(1), Item::Card(2)], &[]).is_err());
}
