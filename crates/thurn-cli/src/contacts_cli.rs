//! Command-line address book management and DAV calendar discovery.

use anyhow::{Result, anyhow, bail};
use crate::terminal::{eprintln, println};
use thurn_base::Paths;
use thurn_pim::addressbook::{self, Book, Entry};
use thurn_app::config::Config;
use thurn_mail::send::block_on;
use thurn_store::store::Store;
use thurn_ical::vcard::{self, Card};

pub fn run(profile: crate::Profile, args: &[String]) -> Result<()> {
    let cmd = args.first().map_or("sync", String::as_str);
    let rest = args.get(1..).unwrap_or_default();
    let (values, switches, max): (&[&str], &[&str], usize) = match cmd {
        "list" | "edit" | "delete" | "import" => (&["book"], &[], 1),
        "show" => (&["book"], &["raw"], 1),
        "add" | "group" => (&["book"], &[], usize::MAX),
        "export" => (&["book"], &[], 0),
        "collected" | "new-local" => (&[], &[], 1),
        "forget" => (&[], &[], usize::MAX),
        "books" | "sync" => (&[], &[], 0),
        _ => return Err(crate::usage("contacts")),
    };
    let opts = crate::accounts_ui::parse_args(rest, values, switches, max)?;
    if !matches!(cmd, "list" | "collected" | "books" | "sync" | "export") && opts.positional.is_empty() {
        return Err(crate::usage("contacts"));
    }
    let (ref cfg, ref paths) = profile.settings(cmd == "new-local")?;
    let book_flag = opts.get("book");
    let plain = &opts.positional;
    let arg = || plain.first().ok_or_else(|| crate::usage("contacts"));
    let selected_books = |store: &Store| -> Result<Vec<Book>> {
        match book_flag.as_deref() {
            Some(name) => Ok(vec![pick_book(cfg, paths, Some(name))?]),
            None => addressbook::books(store, cfg),
        }
    };
    match cmd {
        "sync" => sync(cfg, paths),
        "list" => {
            let store = Store::open(paths)?;
            let books = selected_books(&store)?;
            let q = plain.first().map(|s| s.to_lowercase()).unwrap_or_default();
            let mut all = addressbook::entries(&store, &books)?;
            all.sort_by_key(|e| e.card.name().to_lowercase());
            for e in all.iter().filter(|e| e.card.matches(&q)) {
                let book = books.iter().find(|b| b.id == e.book).map(|b| b.name.as_str()).unwrap_or("");
                if e.card.is_group() {
                    println!("{} (group, {} members) [{book}]", e.card.name(), e.card.members().len());
                } else {
                    let emails: Vec<String> = e.card.emails().into_iter().map(|x| x.1).collect();
                    println!("{} <{}> [{book}]", e.card.name(), emails.join(", "));
                }
            }
            Ok(())
        }
        "collected" => {
            // Collected addresses also feed recipient completion.
            let store = Store::open(paths)?;
            let q = plain.first().map(|s| s.to_lowercase()).unwrap_or_default();
            for c in thurn_store::contacts::load(&store, cfg)? {
                if c.in_book || !c.offered() {
                    continue;
                }
                if !q.is_empty() && !c.email.to_lowercase().contains(&q) && !c.name.as_deref().unwrap_or("").to_lowercase().contains(&q) {
                    continue;
                }
                println!("{}  (wrote {}, from them {})", c.addr(), c.sent, c.received);
            }
            Ok(())
        }
        "forget" => {
            Store::open(paths)?.forget_addresses(plain)?;
            println!("removed {} from Collected Addresses (back when you write to them again)", plain.join(", "));
            Ok(())
        }
        "new-local" => {
            let name = arg()?;
            thurn_store::store::local_pim::create_book(paths, name)?;
            println!("Created local address book {}", name);
            Ok(())
        }
        "books" => {
            for b in addressbook::books(&Store::open(paths)?, cfg)? {
                println!("{} [{}] {}", b.name, cfg.account_label(&b.account), b.url);
            }
            Ok(())
        }
        "show" => {
            let store = Store::open(paths)?;
            let e = find(&store, &selected_books(&store)?, arg()?)?;
            if opts.has("raw") {
                crate::terminal::export(&e.card.to_string().replace("\r\n", "\n"));
            } else {
                std::print!("{}", crate::contact_text::describe(&e.card, true));
            }
            Ok(())
        }
        "add" => {
            let name = arg()?;
            let emails: Vec<(Vec<String>, String)> = plain[1..].iter().map(|e| (vec![], e.to_string())).collect();
            let mut card = Card::new(&addressbook::new_uid(), name);
            card.set_list("EMAIL", &emails);
            let book = pick_book(cfg, paths, book_flag.as_deref())?;
            block_on(addressbook::save(&cfg.pim_account(&book.account)?, paths, &book, None, &card))?;
            println!("added {} to {}", card.name(), book.name);
            Ok(())
        }
        "group" => {
            let name = arg()?;
            let book = pick_book(cfg, paths, book_flag.as_deref())?;
            let store = Store::open(paths)?;
            let mut uids = vec![];
            for m in &plain[1..] {
                uids.push(find(&store, std::slice::from_ref(&book), m)?.card.uid());
            }
            let mut card = Card::new_group(&addressbook::new_uid(), name);
            card.set_members(&uids);
            block_on(addressbook::save(&cfg.pim_account(&book.account)?, paths, &book, None, &card))?;
            println!("added group {name} ({} members) to {}", uids.len(), book.name);
            Ok(())
        }
        "edit" => {
            let store = Store::open(paths)?;
            let e = find(&store, &selected_books(&store)?, arg()?)?;
            let book = book_of(cfg, paths, &e)?;
            let Some(card) = crate::compose_ui::edit_contact(paths, &e.card)? else {
                println!("no change");
                return Ok(());
            };
            block_on(addressbook::save(&cfg.pim_account(&book.account)?, paths, &book, Some(&e), &card))?;
            println!("saved {}", card.name());
            Ok(())
        }
        "delete" => {
            let store = Store::open(paths)?;
            let e = find(&store, &selected_books(&store)?, arg()?)?;
            let book = book_of(cfg, paths, &e)?;
            block_on(addressbook::delete(&cfg.pim_account(&book.account)?, paths, &e))?;
            println!("deleted {}", e.card.name());
            Ok(())
        }
        "import" => {
            let text = std::fs::read_to_string(arg()?)?;
            let book = pick_book(cfg, paths, book_flag.as_deref())?;
            let acct = &cfg.pim_account(&book.account)?;
            let cards = vcard::parse_all(text.trim_start_matches('\u{feff}'));
            if book.account == thurn_app::config::LOCAL_PIM {
                let n = thurn_store::store::local_pim::import_cards(paths, &book, cards)?;
                println!("imported {n} into {}", book.name);
                return Ok(());
            }
            let mut n = 0;
            let total = cards.len();
            for card in cards {
                let name = card.name();
                match block_on(addressbook::import_card(acct, paths, &book, card)) {
                    Ok(_) => n += 1,
                    Err(e) => eprintln!("{name}: {e:#}"),
                }
            }
            println!("imported {n} into {}", book.name);
            anyhow::ensure!(n == total, "{} of {total} cards failed to import", total - n);
            Ok(())
        }
        "export" => {
            let store = Store::open(paths)?;
            let books = selected_books(&store)?;
            for e in addressbook::entries(&store, &books)? {
                crate::terminal::export(&e.card.to_string());
            }
            Ok(())
        }
        _ => unreachable!(),
    }
}

pub fn sync(cfg: &Config, paths: &Paths) -> Result<()> {
    let accts = addressbook::accounts(cfg);
    if accts.is_empty() && addressbook::books(&Store::open(paths)?, cfg)?.is_empty() {
        bail!("no account has address books: add [account.dav] to an account in the config");
    }
    let mut failed = false;
    for a in accts {
        match block_on(addressbook::sync(&a, paths)) {
            Ok(sync) => println!("{}: {sync}", a.label()),
            Err(e) => {
                failed = true;
                eprintln!("{}: {e:#}", a.label());
            }
        }
    }
    let store = Store::open(paths)?;
    let books = addressbook::books(&store, cfg)?;
    println!("{} contacts in {} address books", addressbook::entries(&store, &books)?.len(), books.len());
    if failed { bail!("some address books did not sync") } else { Ok(()) }
}

pub fn calendars(cfg: &Config, paths: &Paths, account: Option<&str>) -> Result<()> {
    let accts: Vec<_> = match account {
        Some(a) => vec![cfg.pim_account(a)?],
        None => addressbook::calendar_servers(cfg),
    };
    if accts.is_empty() {
        bail!("No account is available for calendar discovery. Enable calendars on an account or add a CalDAV account.");
    }
    let (total, mut failed) = (accts.len(), 0);
    for a in accts {
        match block_on(addressbook::calendars(&a, paths)) {
            Ok(cals) => {
                for c in cals {
                    println!("{} [{}] {} {}", c.name, a.name, c.components.join(","), c.url);
                }
            }
            Err(e) => { failed += 1; eprintln!("{}: {e:#}", a.label()); }
        }
    }
    anyhow::ensure!(failed == 0, "{failed} of {total} servers failed");
    Ok(())
}

/// The one contact matching a name or address.
fn find(store: &Store, books: &[Book], what: &str) -> Result<Entry> {
    let q = what.to_lowercase();
    let all = addressbook::entries(store, books)?;
    let exact: Vec<&Entry> = all
        .iter()
        .filter(|e| e.card.name().to_lowercase() == q || e.card.emails().iter().any(|x| x.1.to_lowercase() == q))
        .collect();
    let found: Vec<&Entry> = if exact.is_empty() { all.iter().filter(|e| e.card.matches(&q)).collect() } else { exact };
    match found.as_slice() {
        [one] => Ok((*one).clone()),
        [] => bail!("no contact matches {what:?}"),
        many => bail!(
            "{what:?} matches {}: be more exact",
            many.iter().map(|e| e.card.name()).collect::<Vec<_>>().join(", ")
        ),
    }
}

fn book_of(cfg: &Config, paths: &Paths, e: &Entry) -> Result<Book> {
    addressbook::books(&Store::open(paths)?, cfg)?.into_iter().find(|b| b.id == e.book).ok_or_else(|| anyhow!("its address book is gone; sync"))
}

fn pick_book(cfg: &Config, paths: &Paths, name: Option<&str>) -> Result<Book> {
    let books = addressbook::books(&Store::open(paths)?, cfg)?;
    match name {
        Some(n) => crate::select::one_book(cfg, books, n),
        None => books.into_iter().next().ok_or_else(|| anyhow!("Create an address book with thurn-cli contacts new-local NAME or sync an address book account.")),
    }
}
