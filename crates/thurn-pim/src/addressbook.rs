//! Sync CardDAV and Microsoft Graph address books to the local vCard index and write
//! contact edits back to the server.

mod backend;
mod import;
pub use crate::config::endpoints::contact_accounts as accounts;
pub use crate::model::contact::{Book, Entry};
pub use crate::store::address_books::{books, entries};
pub use import::{CardImport, ImportOptions};

use crate::config::{Account, Auth};
use crate::store::{Store, local_pim};
use crate::config::LOCAL_PIM;
use crate::Paths;
use anyhow::Result;
use backend::{ContactBackend, ContactFolders};
use thurn_ical::vcard::Card;
use thurn_net::dav::Kind;

/// Preserve photos, groups and provider-specific properties the editor doesn't expose.
pub fn export_vcards(store: &Store, book: &Book) -> Result<(String, usize)> {
    let cards = store.cards(Some(book.id))?;
    anyhow::ensure!(!cards.is_empty(), "No contacts are cached for this address book.");
    let mut output = String::new();
    for card in &cards {
        let raw = card.data.trim_end_matches(['\r', '\n']);
        anyhow::ensure!(thurn_ical::vcard::parse(raw).is_some(), "Invalid vCard in the selected address book.");
        output.push_str(raw);
        output.push_str("\r\n");
    }
    Ok((output, cards.len()))
}

/// Microsoft 365 contacts go through Graph (unless a CardDAV server is set).
pub fn uses_graph(acct: &Account) -> bool {
    matches!(acct.auth, Auth::Oauth2 { provider: crate::config::Provider::Microsoft, .. }) && acct.dav.as_ref().is_some_and(|d| d.url.is_none())
}

async fn graph(acct: &Account, paths: &Paths) -> Result<crate::graph::client::Graph> {
    crate::graph::client::Graph::for_account(acct, crate::oauth::graph_token(acct, paths).await?)
}

/// Refresh the folder listing and store contacts whose ETags changed.
async fn sync_graph_with(g: &impl ContactFolders, account: &str, paths: &Paths) -> Result<usize> {
    let folders = g.folders().await?;
    let store = Store::open(paths)?;
    let mut keep = vec![];
    let mut changed = 0;
    for (url, name) in folders {
        let id = graph_book(&store, account, &url, name.as_deref())?;
        keep.push(id);
        let previous = store.dav_state(Kind::Contacts, id)?;
        let now = jiff::Timestamp::now().as_second();
        let skip_probe = previous.token.is_empty() && previous.ctag.strip_prefix("graph-probe:")
            .and_then(|s| s.parse::<i64>().ok()).is_some_and(|t| (0..86400).contains(&now.saturating_sub(t)));
        let delta = if skip_probe { None } else { g.delta(&url, &previous.token).await? };
        let (batch, marker, reason) = match delta {
            Some(batch) => {
                let reason = if !batch.full { "saved cursor" } else if previous.token.is_empty() { "initial delta" } else { "cursor reset" };
                (batch, String::new(), reason)
            }
            None => {
                let marker = if skip_probe { previous.ctag.clone() } else { format!("graph-probe:{now}") };
                (crate::graph_contacts::ContactChanges::listing(g.list(&url).await?), marker, "delta unsupported")
            }
        };
        log::info!(account; "Graph contacts book {id}: full={} reason={reason} entries={}",batch.full,batch.rows.len());
        changed += store.transaction(|s| {
            let state = s.dav_state(Kind::Contacts, id)?;
            anyhow::ensure!(state.token == previous.token && state.ctag == previous.ctag, "Contacts changed during sync");
            let mut count = 0;
            let mut existing = if batch.full {
                s.cards(Some(id))?.into_iter().map(|r| (r.url, r.etag)).collect::<std::collections::HashMap<_,_>>()
            } else { Default::default() };
            for (key, item) in batch.rows {
                let old = existing.remove(&key);
                if let Some(c) = item {
                    if c.etag.is_empty() || old.as_ref() != Some(&c.etag) {
                        s.put_card(id, &key, &c.etag, &c.data)?;
                        count += 1;
                    }
                } else { count += s.delete_card(id, &key)? as usize; }
            }
            for key in existing.keys() { count += s.delete_card(id, key)? as usize; }
            if marker != state.ctag || batch.token != state.token { s.set_book_state(id, &marker, &batch.token)?; }
            Ok(count)
        })?;
    }
    store.drop_books(account, &keep)?;
    Ok(changed)
}

/// A missing Graph display name must preserve the cached folder and its contacts.
fn graph_book(store: &Store, account: &str, url: &str, name: Option<&str>) -> Result<i64> {
    let name = match name {
        Some(n) => n.to_string(),
        None => store.books()?.into_iter().find(|b| b.account == account && b.url == url).map(|b| b.name).unwrap_or_else(|| "Contacts folder".into()),
    };
    store.upsert_book(account, url, &name)
}

pub use crate::dav_client::{client, client_for};
#[cfg(test)] use crate::dav_client::{identical_dav_scopes, select_password};

/// Synchronize one account. Large collections can continue on a later pass.
pub async fn sync(acct: &Account, paths: &Paths) -> Result<crate::SyncOutcome> {
    if acct.jmap_contacts() { return crate::jmap_contacts::sync(acct, paths).await.map(Into::into); }
    if uses_graph(acct) {
        return sync_graph_with(&graph(acct, paths).await?.background(), &acct.name, paths).await.map(Into::into);
    }
    let c = client(acct, paths, Kind::Contacts).await?;
    let found = c.collections(Kind::Contacts).await.map_err(|e| hint(acct, e))?;
    let store = Store::open(paths)?;
    let mut keep = vec![];
    let mut outcome = crate::SyncOutcome::default();
    for col in found {
        let id = store.upsert_book(&acct.name, &col.url, &col.name)?;
        keep.push(id);
        crate::dav_sync::collection(&c, &store, Kind::Contacts, id, &col, &mut outcome).await?;
    }
    store.drop_books(&acct.name, &keep)?;
    Ok(outcome)
}

pub(crate) fn hint(acct: &Account, e: anyhow::Error) -> anyhow::Error {
    let s = format!("{e:#}");
    if s.contains("refused the sign-in") || s.contains("not allowed") {
        if matches!(acct.auth, Auth::Oauth2 { .. }) && acct.dav.as_ref().is_some_and(|d| d.password.is_none() && d.password_cmd.is_none()) {
            return e.context(format!("run `thurn-cli auth {}` again to allow access to contacts", acct.name));
        }
        if acct.dav.as_ref().is_some_and(|d| d.password.is_none() && d.password_cmd.is_none()) {
            return e.context("this server may need an app password for contacts: set password_cmd in [account.dav]");
        }
    }
    e
}

/// Import one contact, preserving identifiers used by group memberships.
pub async fn import_card(acct: &Account, paths: &Paths, book: &Book, mut card: Card) -> Result<String> {
    if card.uid().is_empty() { card.set_text("UID", &new_uid()); }
    save(acct, paths, book, None, &card).await
}

/// Create a card in the specified book or replace the supplied entry. Return its stored URL.
pub async fn save(acct: &Account, paths: &Paths, book: &Book, entry: Option<&Entry>, card: &Card) -> Result<String> {
    if book.account == LOCAL_PIM { return local_pim::save_card(paths, book, entry, card); }
    if acct.jmap_contacts() { return crate::jmap_contacts::save(acct, paths, book, entry, card).await; }
    if uses_graph(acct) {
        return save_with(&graph(acct, paths).await?, paths, None, book, entry, card).await;
    }
    let c = client(acct, paths, Kind::Contacts).await?;
    let store = Store::open(paths)?;
    save_with(&c, paths, Some(store), book, entry, card).await
}

/// `store`: index opened before server write (CardDAV). `None` opens it after (Graph).
async fn save_with(b: &impl ContactBackend, paths: &Paths, store: Option<Store>, book: &Book, entry: Option<&Entry>, card: &Card) -> Result<String> {
    let new = match entry {
        Some(e) => b.update(&e.url, &e.etag, card).await?,
        None => b.create(&book.url, card).await?,
    };
    let store = match store {
        Some(s) => s,
        None => Store::open(paths)?,
    };
    match new.etag {
        Some(etag) => store.put_card(book.id, &new.url, &etag, &new.data)?,
        // Fetch the server copy when a write returns no ETag.
        None => {
            for item in b.fetch(&book.url, &new.url).await? {
                store.put_card(book.id, &item.url, &item.etag, &item.data)?;
            }
        }
    }
    Ok(new.url)
}

pub async fn delete(acct: &Account, paths: &Paths, entry: &Entry) -> Result<()> {
    if acct.name == LOCAL_PIM { return local_pim::delete_card(paths, entry); }
    if acct.jmap_contacts() { return crate::jmap_contacts::delete(acct, paths, entry).await; }
    if uses_graph(acct) { return delete_with(&graph(acct, paths).await?, paths, entry).await; }
    delete_with(&client(acct, paths, Kind::Contacts).await?, paths, entry).await
}

async fn delete_with(b: &impl ContactBackend, paths: &Paths, entry: &Entry) -> Result<()> {
    b.delete(&entry.url, &entry.etag).await?;
    Store::open(paths)?.delete_card(entry.book, &entry.url)?;
    Ok(())
}

pub use crate::ids::new_uid;
pub use crate::calendar::collections::{calendar_servers, calendars};
#[cfg(test)] use crate::calendar::collections::calendar_service;

#[cfg(test)]
mod tests {
    use super::*;
    use super::backend::fake::Fake;
    use crate::send::block_on;

    #[test]
    fn export_keeps_raw_cards_and_only_the_selected_book() -> anyhow::Result<()> {
        use super::*;
        let tmp = tempfile::tempdir()?;
        let paths = Paths { config_file: tmp.path().join("config.toml"), data_dir: tmp.path().join("data") };
        let store = Store::open(&paths)?;
        let id = store.upsert_book("a", "one", "Friends")?;
        let other = store.upsert_book("a", "two", "Work")?;
        let book = Book { id, account: "a".into(), url: "one".into(), name: "Friends".into() };
        assert!(export_vcards(&store, &book).is_err());
        for (target, name) in [(id,"One"),(id,"Two"),(other,"Three")] {
            store.put_card(target, name, "etag", &format!("BEGIN:VCARD\r\nVERSION:3.0\r\nFN:{name}\r\nX-CUSTOM:extra\r\nEND:VCARD"))?;
        }
        let (data, count) = export_vcards(&store, &book)?;
        assert_eq!(count, 2);
        assert_eq!(thurn_ical::vcard::parse_all(&data).len(), 2);
        assert_eq!(data.matches("X-CUSTOM:extra").count(), 2);
        assert!(!data.contains("Three"));
        Ok(())
    }

    #[test]
    fn google_dav_hosts() {
        use crate::config::endpoints::google_host;
        assert!(google_host("https://apidata.googleusercontent.com/caldav/v2/me@gmail.com/user"));
        assert!(google_host("https://www.googleapis.com/carddav/v1/principals/me@gmail.com/"));
        assert!(!google_host("https://caldav.fastmail.com/"));
        assert!(!google_host("https://notgoogle.com.example/"));
    }

    #[test]
    fn cached_collections_follow_each_service_toggle() -> anyhow::Result<()> {
        use super::*;
        use crate::calendar;
        let mut cfg: crate::config::Config = toml::from_str(r#"
            [[account]]
            name = "work"
            [[account.identity]]
            address = "me@example.org"
            [account.imap]
            host = "example.org"
            user = "me"
            [account.auth]
            method = "password"
            [account.cal]
            [account.dav]
            enabled = false

            [[dav]]
            name = "personal"
            kind = "carddav"
            url = "https://example.org/contacts/"
            user = "me"
            [[subscription]]
            name = "Holidays"
            url = "webcal://example.org/feed"
        "#)?;
        let dir = tempfile::tempdir()?;
        let paths = Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().into() };
        let store = Store::open(&paths)?;
        for owner in ["work", "personal", "removed"] {
            let book = store.upsert_book(owner, "/contacts", "Contacts")?;
            let card = Card::new(owner, owner);
            store.put_card(book, "contact", "1", &card.to_string())?;
        }
        for (owner, url) in [("work", "/calendar"), ("removed", "/calendar"), (calendar::SUBSCRIPTIONS, "https://example.org/feed")] {
            let id = store.upsert_calendar(owner, url, "Calendar", "", false, false)?;
            store.put_event(id, "event", "1", "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:meeting\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n")?;
        }
        let visible = |cfg: &crate::config::Config| -> anyhow::Result<_> {
            let books = books(&store, cfg)?;
            let cards = entries(&store, &books)?.into_iter().map(|e| e.card.uid()).collect::<Vec<_>>();
            let calendars = calendar::visible_calendars(&store, cfg)?;
            let objects = calendar::calendar_objects(&store, &calendars)?;
            assert_eq!(objects.len(), calendars.len());
            Ok((cards, calendars.into_iter().map(|c| c.account).collect::<Vec<_>>()))
        };
        let initial = visible(&cfg)?;
        assert_eq!(initial.0, ["personal"]);
        assert_eq!(initial.1, [calendar::SUBSCRIPTIONS, "work"]);
        cfg.accounts[0].dav.as_mut().unwrap().enabled = Some(true);
        cfg.accounts[0].cal.as_mut().unwrap().enabled = Some(false);
        cfg.dav[0].enabled = Some(false);
        let changed = visible(&cfg)?;
        assert_eq!(changed.0, ["work"]);
        assert_eq!(changed.1, [calendar::SUBSCRIPTIONS]);
        cfg.accounts[0].dav.as_mut().unwrap().enabled = Some(false);
        cfg.accounts[0].cal.as_mut().unwrap().enabled = Some(true);
        cfg.dav[0].enabled = None;
        assert_eq!(visible(&cfg)?, initial);
        Ok(())
    }

    /// A Graph folder listed with its id but no name keeps its
    /// cached cards and its previous name.
    #[test]
    fn graph_folder_without_a_name_keeps_its_cards() -> anyhow::Result<()> {
        use super::*;
        let dir = tempfile::tempdir()?;
        let paths = Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().into() };
        let store = Store::open(&paths)?;
        let url = "https://graph.microsoft.com/v1.0/me/contactFolders/W/contacts";
        let book = graph_book(&store, "m", url, Some("Work"))?;
        store.put_card(book, "https://graph.microsoft.com/v1.0/me/contacts/1", "e1", "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:A\r\nEND:VCARD\r\n")?;
        let again = graph_book(&store, "m", url, None)?;
        assert_eq!(again, book);
        store.drop_books("m", &[again])?;
        assert_eq!(store.cards(Some(book))?.len(), 1);
        assert_eq!(store.books()?.iter().find(|b| b.id == book).map(|b| b.name.as_str()), Some("Work"));
        let new = graph_book(&store, "m", "https://graph.microsoft.com/v1.0/me/contactFolders/N/contacts", None)?;
        assert_eq!(store.books()?.iter().find(|b| b.id == new).map(|b| b.name.as_str()), Some("Contacts folder"));
        Ok(())
    }

    /// Store with one book `/b/` that holds card `/b/1`, ETag `e1`, name `Old`.
    fn indexed() -> anyhow::Result<(tempfile::TempDir, Paths, Book, Entry)> {
        let dir = tempfile::tempdir()?;
        let paths = Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().into() };
        let store = Store::open(&paths)?;
        let id = store.upsert_book("a", "/b/", "Book")?;
        let card = Card::new("1", "Old");
        store.put_card(id, "/b/1", "e1", &card.to_string())?;
        let book = Book { id, account: "a".into(), url: "/b/".into(), name: "Book".into() };
        let entry = Entry { id: store.cards(Some(id))?[0].id, book: id, url: "/b/1".into(), etag: "e1".into(), card };
        Ok((dir, paths, book, entry))
    }

    /// URL, ETag and name of every cached card, sorted.
    fn cached(paths: &Paths) -> Vec<(String, String, String)> {
        let mut all: Vec<_> = Store::open(paths).unwrap().cards(None).unwrap().into_iter()
            .map(|c| (c.url, c.etag, thurn_ical::vcard::parse(&c.data).unwrap().name())).collect();
        all.sort();
        all
    }

    fn row(url: &str, etag: &str, name: &str) -> (String, String, String) { (url.into(), etag.into(), name.into()) }

    #[test]
    fn failed_server_writes_leave_the_index_untouched() -> anyhow::Result<()> {
        let (_dir, paths, book, entry) = indexed()?;
        let new = Card::new("2", "New");
        for (fail, sent) in [("create", "create /b/"), ("update", "update /b/1 e1"), ("delete", "delete /b/1 e1")] {
            // CardDAV opens index first, Graph opens it after write.
            for early in [true, false] {
                let fake = Fake { fail: Some(fail), etag: Some("e2"), ..Fake::default() };
                let store = early.then(|| Store::open(&paths)).transpose()?;
                let result = match fail {
                    "create" => block_on(save_with(&fake, &paths, store, &book, None, &new)).map(|_| ()),
                    "update" => block_on(save_with(&fake, &paths, store, &book, Some(&entry), &new)).map(|_| ()),
                    _ => block_on(delete_with(&fake, &paths, &entry)),
                };
                assert!(result.is_err(), "{fail}");
                assert_eq!(*fake.calls.lock().unwrap(), [sent]);
                assert_eq!(cached(&paths), [row("/b/1", "e1", "Old")], "{fail}");
            }
        }
        let fake = Fake::default();
        block_on(delete_with(&fake, &paths, &entry))?;
        assert!(cached(&paths).is_empty());
        Ok(())
    }

    #[test]
    fn write_without_an_etag_stores_the_server_copy() -> anyhow::Result<()> {
        let (_dir, paths, book, entry) = indexed()?;
        let sent = Card::new("1", "Sent");
        let copy = vec![thurn_net::dav::Item { url: "/b/1".into(), etag: "s1".into(), data: Card::new("1", "Server").to_string() }];
        let fake = Fake { copy: copy.clone(), ..Fake::default() };
        let url = block_on(save_with(&fake, &paths, Some(Store::open(&paths)?), &book, Some(&entry), &sent))?;
        assert_eq!(url, "/b/1");
        assert_eq!(*fake.calls.lock().unwrap(), ["update /b/1 e1", "fetch /b/ /b/1"]);
        assert_eq!(cached(&paths), [row("/b/1", "s1", "Server")]);
        // ETag in reply: sent card is stored, nothing fetched.
        let fake = Fake { etag: Some("e2"), copy, ..Fake::default() };
        block_on(save_with(&fake, &paths, Some(Store::open(&paths)?), &book, Some(&entry), &sent))?;
        assert_eq!(*fake.calls.lock().unwrap(), ["update /b/1 e1"]);
        assert_eq!(cached(&paths), [row("/b/1", "e2", "Sent")]);
        Ok(())
    }

    #[test]
    fn graph_sync_stores_changes_and_drops_only_after_a_complete_listing() -> anyhow::Result<()> {
        let (_dir, paths, book, _) = indexed()?;
        let store = Store::open(&paths)?;
        store.put_card(book.id, "/b/2", "e1", &Card::new("2", "Old").to_string())?;
        store.put_card(book.id, "/b/3", "e1", &Card::new("3", "Old").to_string())?;
        let gone = store.upsert_book("a", "/gone/", "Gone")?;
        store.put_card(gone, "/gone/1", "e1", &Card::new("g", "Old").to_string())?;
        let other = store.upsert_book("other", "/other/", "Other")?;
        store.put_card(other, "/other/1", "e1", &Card::new("o", "Old").to_string())?;
        let before = cached(&paths);
        // `/b/1` unchanged, `/b/2` edited, `/b/3` vanished, `/n/1` new.
        let mut fake = Fake {
            folders: vec![("/b/", "Book"), ("/n/", "New")],
            cards: vec![("/b/", "/b/1", "e1"), ("/b/", "/b/2", "e2"), ("/n/", "/n/1", "e1")],
            ..Fake::default()
        };
        for fail in ["folders", "list /b/"] {
            fake.fail = Some(fail);
            assert!(block_on(sync_graph_with(&fake, "a", &paths)).is_err());
            assert_eq!(cached(&paths), before, "{fail}");
        }
        // First folder is committed, vanished book waits for complete pass.
        fake.fail = Some("list /n/");
        assert!(block_on(sync_graph_with(&fake, "a", &paths)).is_err());
        assert!(store.books()?.iter().any(|b| b.id == gone));
        assert_eq!(cached(&paths), [row("/b/1", "e1", "Old"), row("/b/2", "e2", "Server e2"), row("/gone/1", "e1", "Old"), row("/other/1", "e1", "Old")]);
        store.put_card(book.id, "/b/2", "e1", &Card::new("2", "Old").to_string())?;
        store.put_card(book.id, "/b/3", "e1", &Card::new("3", "Old").to_string())?;
        fake.fail = None;
        assert_eq!(block_on(sync_graph_with(&fake, "a", &paths))?, 3);
        assert_eq!(cached(&paths), [row("/b/1", "e1", "Old"), row("/b/2", "e2", "Server e2"), row("/n/1", "e1", "Server e1"), row("/other/1", "e1", "Old")]);
        assert!(!store.books()?.iter().any(|b| b.id == gone));
        assert_eq!(block_on(sync_graph_with(&fake, "a", &paths))?, 0);
        Ok(())
    }

    #[test]
    fn service_passwords_and_legacy_origins() {
        use super::*;
        let config: crate::config::Config = toml::from_str(r#"
            [[account]]
            name = "mail"
            [[account.identity]]
            address = "user@example.test"
            [account.imap]
            host = "example.test"
            user = "user"
            [account.auth]
            method = "password"
            [account.dav]
            url = "https://dav.example.test/contacts/"
            allowed_origins = ["https://contacts.example.test"]
            [account.cal]
            url = "https://dav.example.test/calendar/"
        "#).unwrap();
        let mut a = config.accounts[0].clone();
        let entry = |legacy| Some(("contacts".to_string(), legacy));
        assert!(select_password(&a, Kind::Calendars, None, entry(false)).unwrap().is_none());
        assert_eq!(select_password(&a, Kind::Contacts, None, entry(false)).unwrap().unwrap().0, "contacts");
        let (password, scope) = select_password(&a, Kind::Calendars, None, entry(true)).unwrap().unwrap();
        assert_eq!(password, "contacts");
        assert!(scope.is_some());
        assert!(!identical_dav_scopes(&a).unwrap());
        a.cal.as_mut().unwrap().allowed_origins = a.dav.as_ref().unwrap().allowed_origins.clone();
        assert!(identical_dav_scopes(&a).unwrap());
        for url in ["http://dav.example.test", "https://dav.example.test:8443", "https://calendar.example.test"] {
            a.cal.as_mut().unwrap().url = Some(url.into());
            assert!(select_password(&a, Kind::Calendars, None, entry(true)).is_err());
            assert!(select_password(&a, Kind::Contacts, None, entry(true)).is_err());
            assert_eq!(select_password(&a, Kind::Calendars, Some("calendar".into()), entry(true)).unwrap().unwrap().0, "calendar");
        }
    }

    #[test]
    fn contacts_only_accounts_list_calendars_on_their_contacts_server() {
        use super::*;
        let config: crate::config::Config = toml::from_str(r#"
            [[account]]
            name = "legacy"
            [[account.identity]]
            address = "user@example.test"
            [account.imap]
            host = "example.test"
            user = "user"
            [account.auth]
            method = "password"
            [account.dav]
            url = "https://contacts.example.test/"

            [[account]]
            name = "both"
            [[account.identity]]
            address = "user@example.test"
            [account.imap]
            host = "example.test"
            user = "user"
            [account.auth]
            method = "password"
            [account.dav]
            url = "https://contacts.example.test/"
            [account.cal]
            url = "https://calendar.example.test/"

            [[account]]
            name = "off"
            [[account.identity]]
            address = "user@example.test"
            [account.imap]
            host = "example.test"
            user = "user"
            [account.auth]
            method = "password"
            [account.dav]
            url = "https://contacts.example.test/"
            [account.cal]
            enabled = false

            [[dav]]
            name = "book"
            kind = "carddav"
            url = "https://book.example.test/"
            user = "u"

            [[dav]]
            name = "cal"
            kind = "caldav"
            url = "https://cal.example.test/"
            user = "u"
        "#).unwrap();
        let names: Vec<_> = calendar_servers(&config).into_iter().map(|a| a.name).collect();
        assert_eq!(names, ["both", "cal", "legacy", "book"]);
        for (name, kind) in [("legacy", Kind::Contacts), ("book", Kind::Contacts), ("both", Kind::Calendars), ("cal", Kind::Calendars), ("off", Kind::Calendars)] {
            // Implicit and named account selection must resolve to the same service.
            assert_eq!(calendar_service(&config.pim_account(name).unwrap()).unwrap(), kind, "{name}");
        }
        let mut none = config.pim_account("legacy").unwrap();
        none.dav = None;
        assert!(calendar_service(&none).is_err());
    }

    #[test]
    fn uid_shape() {
        let u = super::new_uid();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
    }
}
