//! Command-line address book management and DAV calendar discovery.

use anyhow::{Result, anyhow, bail};
use crate::terminal::{eprintln, println};
use thurn_core::Paths;
use thurn_core::addressbook::{self, Book, Entry};
use thurn_core::config::Config;
use thurn_core::send::block_on;
use thurn_core::store::Store;
use thurn_dav::vcard::{self, Card};

pub fn run(cfg: &Config, paths: &Paths, args: &[String]) -> Result<()> {
    let book_flag = args.iter().position(|a| a == "--book")
        .map(|i| args.get(i + 1).cloned().ok_or_else(|| anyhow!("--book requires a name"))).transpose()?;
    let plain: Vec<&String> = {
        let mut skip = false;
        args.iter()
            .filter(|a| {
                let s = skip;
                skip = *a == "--book";
                !s && !skip
            })
            .collect()
    };
    let arg = |i: usize| plain.get(i).copied().cloned().ok_or_else(|| anyhow!("{}", crate::USAGE));
    let selected_books = |store: &Store| -> Result<Vec<Book>> {
        match book_flag.as_deref() {
            Some(name) => Ok(vec![pick_book(cfg, paths, Some(name))?]),
            None => addressbook::books(store, cfg),
        }
    };
    match args.first().map(String::as_str) {
        None | Some("sync") => sync(cfg, paths),
        Some("list") => {
            let store = Store::open(paths)?;
            let books = selected_books(&store)?;
            let q = plain.get(1).map(|s| s.to_lowercase()).unwrap_or_default();
            let mut all = addressbook::entries(&store, &books)?;
            all.sort_by_key(|e| e.card.name().to_lowercase());
            for e in all.iter().filter(|e| q.is_empty() || matches(e, &q)) {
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
        Some("collected") => {
            // Collected addresses also feed recipient completion.
            let store = Store::open(paths)?;
            let q = plain.get(1).map(|s| s.to_lowercase()).unwrap_or_default();
            for c in thurn_core::contacts::load(&store, cfg)? {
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
        Some("forget") => {
            let list: Vec<String> = plain[1..].iter().map(|s| s.to_string()).collect();
            if list.is_empty() {
                bail!("{}", crate::USAGE);
            }
            Store::open(paths)?.forget_addresses(&list)?;
            println!("removed {} from Collected Addresses (back when you write to them again)", list.join(", "));
            Ok(())
        }
        Some("new-local") => {
            anyhow::ensure!(args.len() == 2, "contacts new-local requires one name");
            thurn_core::store::local_pim::create_book(paths, &args[1])?;
            println!("Created local address book {}", args[1]);
            Ok(())
        }
        Some("books") => {
            for b in addressbook::books(&Store::open(paths)?, cfg)? {
                println!("{} [{}] {}", b.name, cfg.account_label(&b.account), b.url);
            }
            Ok(())
        }
        Some("show") => {
            let store = Store::open(paths)?;
            let e = find(&store, &selected_books(&store)?, &arg(1)?)?;
            if args.iter().any(|a| a == "--raw") {
                crate::terminal::export(&e.card.to_string().replace("\r\n", "\n"));
            } else {
                std::print!("{}", describe(&e.card));
            }
            Ok(())
        }
        Some("add") => {
            let name = plain.get(1).ok_or_else(|| anyhow!("{}", crate::USAGE))?;
            let emails: Vec<(Vec<String>, String)> = plain[2..].iter().map(|e| (vec![], e.to_string())).collect();
            let mut card = Card::new(&addressbook::new_uid(), name);
            card.set_list("EMAIL", &emails);
            let book = pick_book(cfg, paths, book_flag.as_deref())?;
            block_on(addressbook::save(&cfg.pim_account(&book.account)?, paths, &book, None, &card))?;
            println!("added {} to {}", card.name(), book.name);
            Ok(())
        }
        Some("group") => {
            let name = plain.get(1).ok_or_else(|| anyhow!("{}", crate::USAGE))?;
            let book = pick_book(cfg, paths, book_flag.as_deref())?;
            let store = Store::open(paths)?;
            let mut uids = vec![];
            for m in &plain[2..] {
                uids.push(find(&store, std::slice::from_ref(&book), m)?.card.uid());
            }
            let mut card = Card::new_group(&addressbook::new_uid(), name);
            card.set_members(&uids);
            block_on(addressbook::save(&cfg.pim_account(&book.account)?, paths, &book, None, &card))?;
            println!("added group {name} ({} members) to {}", uids.len(), book.name);
            Ok(())
        }
        Some("edit") => {
            let store = Store::open(paths)?;
            let e = find(&store, &selected_books(&store)?, &arg(1)?)?;
            let book = book_of(cfg, paths, &e)?;
            let dir = std::env::temp_dir().join(format!("thurn-card-{}", std::process::id()));
            std::fs::create_dir_all(&dir)?;
            let file = dir.join("contact.vcf");
            std::fs::write(&file, e.card.to_string().replace("\r\n", "\n"))?;
            let r = crate::compose_ui::run_editor(&file).and_then(|_| Ok(std::fs::read_to_string(&file)?));
            let _ = std::fs::remove_dir_all(&dir);
            let text = r?;
            let card = vcard::parse(&text).ok_or_else(|| anyhow!("that isn't a vCard any more; nothing saved"))?;
            if card == e.card {
                println!("no change");
                return Ok(());
            }
            block_on(addressbook::save(&cfg.pim_account(&book.account)?, paths, &book, Some(&e), &card))?;
            println!("saved {}", card.name());
            Ok(())
        }
        Some("delete") => {
            let store = Store::open(paths)?;
            let e = find(&store, &selected_books(&store)?, &arg(1)?)?;
            let book = book_of(cfg, paths, &e)?;
            block_on(addressbook::delete(&cfg.pim_account(&book.account)?, paths, &e))?;
            println!("deleted {}", e.card.name());
            Ok(())
        }
        Some("import") => {
            let text = std::fs::read_to_string(arg(1)?)?;
            let book = pick_book(cfg, paths, book_flag.as_deref())?;
            let acct = &cfg.pim_account(&book.account)?;
            let cards = vcard::parse_all(text.trim_start_matches('\u{feff}'));
            if book.account == thurn_core::config::LOCAL_PIM {
                let n = thurn_core::store::local_pim::import_cards(paths, &book, cards)?;
                println!("imported {n} into {}", book.name);
                return Ok(());
            }
            let mut n = 0;
            for card in cards {
                let name = card.name();
                match block_on(addressbook::import_card(acct, paths, &book, card)) {
                    Ok(_) => n += 1,
                    Err(e) => eprintln!("{name}: {e:#}"),
                }
            }
            println!("imported {n} into {}", book.name);
            Ok(())
        }
        Some("export") => {
            let store = Store::open(paths)?;
            let books = selected_books(&store)?;
            for e in addressbook::entries(&store, &books)? {
                crate::terminal::export(&e.card.to_string());
            }
            Ok(())
        }
        Some(x) => bail!("thurn-cli contacts {x}: unknown\n{}", crate::USAGE),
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
            Ok(n) => println!("{}: {n} changes", a.label()),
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
    for a in accts {
        match block_on(addressbook::calendars(&a, paths)) {
            Ok(cals) => {
                for c in cals {
                    println!("{} [{}] {} {}", c.name, a.name, c.components.join(","), c.url);
                }
            }
            Err(e) => eprintln!("{}: {e:#}", a.label()),
        }
    }
    Ok(())
}

fn matches(e: &Entry, q: &str) -> bool {
    e.card.name().to_lowercase().contains(q) || e.card.emails().iter().any(|x| x.1.to_lowercase().contains(q))
}

/// The one contact matching a name or address.
fn find(store: &Store, books: &[Book], what: &str) -> Result<Entry> {
    let q = what.to_lowercase();
    let all = addressbook::entries(store, books)?;
    let exact: Vec<&Entry> = all
        .iter()
        .filter(|e| e.card.name().to_lowercase() == q || e.card.emails().iter().any(|x| x.1.to_lowercase() == q))
        .collect();
    let found: Vec<&Entry> = if exact.is_empty() { all.iter().filter(|e| matches(e, &q)).collect() } else { exact };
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
        Some(n) => {
            let mut found = books.into_iter().filter(|b| b.name.eq_ignore_ascii_case(n) || b.url == n);
            let book = found.next().ok_or_else(|| anyhow!("no address book {n:?}"))?;
            anyhow::ensure!(found.next().is_none(), "Multiple address books match {n:?}. Use the URL from contacts books.");
            Ok(book)
        }
        None => books.into_iter().next().ok_or_else(|| anyhow!("Create an address book with thurn-cli contacts new-local NAME or sync an address book account.")),
    }
}

/// A card as lines of "label: value".
pub fn describe(c: &Card) -> String {
    let mut out = format!("{}\n", thurn_core::terminal_text(&c.name(), false));
    let mut line = |k: &str, v: &str| {
        if !v.trim().is_empty() {
            out += &format!("  {}: {}\n", thurn_core::terminal_text(k, false), thurn_core::terminal_text(&v.trim().replace('\n', " / "), false));
        }
    };
    let p = c.name_parts();
    line("name", format!("{} | {} | {} | {} | {}", p[0], p[1], p[2], p[3], p[4]).trim_matches(|ch| ch == ' ' || ch == '|'));
    line("nickname", &c.text("NICKNAME"));
    line("maiden name", &c.text("X-MAIDENNAME"));
    line("phonetic", &format!("{} {}", c.text("X-PHONETIC-FIRST-NAME"), c.text("X-PHONETIC-LAST-NAME")));
    let (co, dept) = c.company();
    line("company", &[co, dept].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(", "));
    line("job title", &c.text("TITLE"));
    if c.is_company() {
        line("shown as", "company");
    }
    for (kind, what) in [("TEL", "phone"), ("EMAIL", "email"), ("URL", "web"), ("X-ABDATE", "date"), ("X-ABRELATEDNAMES", "related"), ("X-SOCIALPROFILE", "social")] {
        for f in c.fields(kind) {
            line(&format!("{what} ({})", f.label), &f.value);
        }
    }
    for a in c.postal() {
        let city = [a.city.as_str(), a.region.as_str(), a.code.as_str()].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" ");
        line(&format!("address ({})", a.label), &[a.street.clone(), city, a.country.clone()].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(", "));
    }
    for f in c.ims() {
        line(&format!("im ({})", f.label), &f.value);
    }
    line("birthday", &c.birthday());
    if let Some((b, m)) = c.photo() {
        line("photo", &format!("{m}, {} KB", b.len().div_ceil(1024)));
    }
    line("note", &c.text("NOTE"));
    out
}
