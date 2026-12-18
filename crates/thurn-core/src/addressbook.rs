//! Sync CardDAV and Microsoft Graph address books to the local vCard index and write
//! contact edits back to the server.

use crate::config::{Account, Auth};
use crate::store::{Store, local_pim};
use crate::config::LOCAL_PIM;
use crate::Paths;
use anyhow::{Context, Result, bail};
use thurn_dav::vcard::Card;
use thurn_dav::{Client, Kind};

#[derive(Clone, Debug)]
pub struct Book {
    pub id: i64,
    pub account: String,
    pub url: String,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub id: i64,
    pub book: i64,
    pub url: String,
    pub etag: String,
    pub card: Card,
}

pub fn books(store: &Store, cfg: &crate::config::Config) -> Result<Vec<Book>> {
    let enabled = accounts(cfg);
    let mut books: Vec<_> = store.books()?.into_iter().filter(|b| b.account == LOCAL_PIM || enabled.iter().any(|a| a.name == b.account)).map(|b| Book { id: b.id, account: b.account, url: b.url, name: b.name }).collect();
    books.sort_by_key(|b| b.account == LOCAL_PIM);
    Ok(books)
}

/// Preserve photos, groups and provider-specific properties the editor doesn't expose.
pub fn export_vcards(store: &Store, book: &Book) -> Result<(String, usize)> {
    let cards = store.cards(Some(book.id))?;
    anyhow::ensure!(!cards.is_empty(), "No contacts are cached for this address book.");
    let mut output = String::new();
    for card in &cards {
        let raw = card.data.trim_end_matches(['\r', '\n']);
        anyhow::ensure!(thurn_dav::vcard::parse(raw).is_some(), "Invalid vCard in the selected address book.");
        output.push_str(raw);
        output.push_str("\r\n");
    }
    Ok((output, cards.len()))
}

pub fn entries(store: &Store, books: &[Book]) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for book in books {
        entries.extend(store.cards(Some(book.id))?.into_iter().filter_map(|r| Some(Entry {
            id: r.id, book: r.collection, url: r.url, etag: r.etag, card: thurn_dav::vcard::parse(&r.data)?,
        })));
    }
    Ok(entries)
}

/// Include enabled mail-account address books and standalone CardDAV accounts.
pub fn accounts(cfg: &crate::config::Config) -> Vec<Account> {
    let mut v: Vec<Account> = cfg.accounts.iter().filter(|a| a.dav.as_ref().is_some_and(|d| d.enabled != Some(false))).cloned().collect();
    for d in cfg.dav.iter().filter(|d| d.kind == crate::config::DavKind::Carddav && d.enabled != Some(false)) {
        if let Ok(a) = cfg.pim_account(&d.name) {
            v.push(a);
        }
    }
    v
}

/// Microsoft 365 contacts go through Graph (unless a CardDAV server is set).
pub fn uses_graph(acct: &Account) -> bool {
    matches!(acct.auth, Auth::Oauth2 { provider: crate::config::Provider::Microsoft, .. }) && acct.dav.as_ref().is_some_and(|d| d.url.is_none())
}

async fn graph(acct: &Account, paths: &Paths) -> Result<crate::graph_contacts::Graph> {
    crate::graph_contacts::Graph::new(crate::oauth::graph_token(acct, paths).await?)
}

/// Refresh the folder listing and store contacts whose ETags changed.
async fn sync_graph(acct: &Account, paths: &Paths) -> Result<usize> {
    let g = graph(acct, paths).await?;
    let folders = g.folders().await?;
    let store = Store::open(paths)?;
    let mut keep = vec![];
    let mut changed = 0;
    for (url, name) in folders {
        let id = graph_book(&store, &acct.name, &url, name.as_deref())?;
        keep.push(id);
        let have = store.cards(Some(id))?;
        let now = g.list(&url).await?;
        for c in &now {
            if have.iter().find(|h| h.url == c.url).map(|h| h.etag.as_str()) != Some(c.etag.as_str()) {
                store.put_card(id, &c.url, &c.etag, &c.data)?;
                changed += 1;
            }
        }
        for h in &have {
            if !now.iter().any(|c| c.url == h.url) {
                changed += store.delete_card(id, &h.url)? as usize;
            }
        }
    }
    store.drop_books(&acct.name, &keep)?;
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

/// A client signed in for this account's DAV server.
pub async fn client(acct: &Account, paths: &Paths, kind: Kind) -> Result<Client> {
    let dav = match kind {
        Kind::Contacts => &acct.dav,
        Kind::Calendars => &acct.cal,
    }.as_ref().context("DAV service is not configured")?;
    client_for(acct, paths, dav, kind).await
}

fn dav_base(acct: &Account, dav: &crate::config::Dav, kind: Kind) -> Result<String> {
    let user = dav.user.clone().unwrap_or_else(|| acct.user().to_string());
    let email = acct.identities.first().map(|i| i.address.clone()).unwrap_or_else(|| user.clone());
    match &dav.url {
        Some(u) => Ok(u.clone()),
        None if matches!(acct.auth, Auth::Oauth2 { provider: crate::config::Provider::Google, .. }) =>
            Ok(thurn_dav::google_url(&user, kind)),
        None if acct.fastmail_server() => thurn_dav::preset("fastmail.com", kind).context("Fastmail DAV preset missing"),
        None => thurn_dav::preset(&email, kind)
            .or_else(|| thurn_dav::preset(&user, kind))
            .or_else(|| email.rsplit_once('@').map(|(_, d)| format!("https://{d}/")))
            .with_context(|| format!("account {}: set the server address", acct.name)),
    }
}

fn service_scope(acct: &Account, dav: &crate::config::Dav, kind: Kind) -> Result<thurn_dav::AllowedOrigins> {
    let url = thurn_dav::server_url(&dav_base(acct, dav, kind)?)?;
    thurn_dav::AllowedOrigins::new(&url, &dav.allowed_origins)
}

fn shared_dav_origin(acct: &Account) -> Result<bool> {
    let (Some(contacts), Some(calendar)) = (&acct.dav, &acct.cal) else { return Ok(false) };
    Ok(thurn_dav::server_url(&dav_base(acct, contacts, Kind::Contacts)?)?.origin()
        == thurn_dav::server_url(&dav_base(acct, calendar, Kind::Calendars)?)?.origin())
}

/// A shared password can become two independent passwords only if neither gains access to another origin.
pub(crate) fn identical_dav_scopes(acct: &Account) -> Result<bool> {
    let (Some(contacts), Some(calendar)) = (&acct.dav, &acct.cal) else { return Ok(false) };
    Ok(shared_dav_origin(acct)? && service_scope(acct, contacts, Kind::Contacts)? == service_scope(acct, calendar, Kind::Calendars)?)
}

fn select_password(acct: &Account, kind: Kind, calendar: Option<String>, contacts: Option<(String, bool)>)
    -> Result<Option<(String, Option<thurn_dav::AllowedOrigins>)>> {
    if kind == Kind::Calendars && let Some(password) = calendar {
        return Ok(Some((password, None)));
    }
    let Some((password, legacy)) = contacts else { return Ok(None) };
    if !legacy {
        return Ok((kind == Kind::Contacts).then_some((password, None)));
    }
    if kind == Kind::Contacts && acct.cal.is_none() {
        return Ok(Some((password, None)));
    }
    anyhow::ensure!(shared_dav_origin(acct)?, "{}: set the {} password in Account Settings to replace the shared DAV credential",
                    acct.name, if kind == Kind::Contacts { "contacts" } else { "calendar" });
    let other = match kind {
        Kind::Contacts => service_scope(acct, acct.cal.as_ref().unwrap(), Kind::Calendars)?,
        Kind::Calendars => service_scope(acct, acct.dav.as_ref().unwrap(), Kind::Contacts)?,
    };
    Ok(Some((password, Some(other))))
}

async fn keyring_password(acct: &Account, kind: Kind) -> Result<Option<(String, Option<thurn_dav::AllowedOrigins>)>> {
    // Standalone DAV accounts use the account password.
    if acct.imap.is_none() && acct.jmap.is_none() {
        return Ok(None);
    }
    let name = acct.name.clone();
    let lookup = tokio::task::spawn_blocking(move || -> Result<_> {
        if kind == Kind::Calendars && let Some(cal) = crate::secrets::lookup("cal", &name)? {
            return Ok((Some(cal), None));
        }
        Ok((None, crate::secrets::lookup_entry("dav", &name)?))
    }).await?;
    match lookup {
        Ok((calendar, contacts)) => select_password(acct, kind, calendar, contacts),
        Err(e) => {
            log::warn!("keyring: {e:#}");
            Ok(None)
        }
    }
}

pub(crate) fn validate_oauth(cfg: &crate::config::Config, acct: &Account) -> Result<()> {
    for (settings, kind) in [(&acct.dav, Kind::Contacts), (&acct.cal, Kind::Calendars)] {
        let Some(dav) = settings else { continue };
        let source = match &dav.oauth_account {
            Some(name) => cfg.account(name)?,
            None if acct.oauth_provider().is_none() || dav.password.is_some() || dav.password_cmd.is_some() => continue,
            None if dav.jmap || (acct.is_microsoft() && dav.url.is_none()) => {
                anyhow::ensure!(dav.allowed_origins.is_empty(), "{}: OAuth does not allow extra DAV origins", acct.label());
                continue;
            }
            None => acct,
        };
        check_bearer(source, &dav_base(acct, dav, kind)?, dav, kind)?;
    }
    Ok(())
}

pub(crate) fn check_bearer(acct: &Account, base: &str, dav: &crate::config::Dav, kind: Kind) -> Result<()> {
    use crate::config::Provider;
    let provider = acct.oauth_provider().context("The linked account must use OAuth")?;
    let url = thurn_dav::server_url(base)?;
    let host = url.host_str().unwrap_or_default();
    let allowed = match provider {
        Provider::Google => matches!(host, "apidata.googleusercontent.com" | "www.googleapis.com"),
        Provider::Microsoft => host == "graph.microsoft.com",
        Provider::Fastmail => host == if kind == Kind::Contacts { "carddav.fastmail.com" } else { "caldav.fastmail.com" },
    };
    anyhow::ensure!(allowed && url.scheme() == "https" && url.port().is_none() && dav.allowed_origins.is_empty(),
        "{}: {provider:?} sign-in requires a {provider:?} HTTPS server without extra origins. Check {host} or set a separate DAV credential.", acct.label());
    Ok(())
}

/// A client for these DAV settings (`[account.dav]` or `[account.cal]`).
pub async fn client_for(acct: &Account, paths: &Paths, dav: &crate::config::Dav, kind: Kind) -> Result<Client> {
    let user = dav.user.clone().unwrap_or_else(|| acct.user().to_string());
    let base = dav_base(acct, dav, kind)?;
    thurn_dav::server_url(&base)?;
    // Fail before even looking for an optional DAV password in secure storage.
    if acct.oauth_provider().is_some() && dav.oauth_account.is_none() && dav.password_cmd.is_none() && dav.password.is_none() {
        check_bearer(acct, &base, dav, kind)?;
    }
    let mut shared_scope = None;
    let auth = if let Some(o) = &dav.oauth_account {
        // Reuse the linked mail account's OAuth grant.
        let cfg = crate::config::Config::load(&paths.config_file)?;
        let source = cfg.account(o)?;
        check_bearer(source, &base, dav, kind)?;
        thurn_dav::Auth::Bearer(crate::oauth::access_token(source, paths).await?)
    } else if let Some(cmd) = &dav.password_cmd {
        thurn_dav::Auth::Basic(user, crate::imap::run_password_cmd(cmd).await?)
    } else if let Some(p) = &dav.password {
        thurn_dav::Auth::Basic(user, p.clone())
    } else if let Some((p, scope)) = keyring_password(acct, kind).await? {
        shared_scope = scope;
        thurn_dav::Auth::Basic(user, p)
    } else {
        match &acct.auth {
            Auth::Token { .. } if acct.fastmail_server() => bail!("Set a DAV app password in Account Settings; Fastmail API tokens are for JMAP"),
            Auth::Oauth2 { .. } => thurn_dav::Auth::Bearer(crate::oauth::access_token(acct, paths).await?),
            Auth::Password { .. } => thurn_dav::Auth::Basic(user, crate::imap::password(acct).await?),
            Auth::Token { .. } => thurn_dav::Auth::Bearer(crate::imap::password(acct).await?),
        }
    };
    // Google DAV requires OAuth even when the account has an app password.
    if matches!(auth, thurn_dav::Auth::Basic(..)) && google_dav(&base) {
        anyhow::bail!(
            "Google {} only work with Google sign-in, not an app password (which is for mail only). \
             Turn them off for this account, subscribe to the calendar's secret address in iCal format \
             (Google Calendar settings → Integrate calendar), or switch the account to Google sign-in (Account Settings → account type Gmail)",
            if kind == Kind::Contacts { "contacts" } else { "calendars" }
        );
    }
    Client::with_origins(&base, auth, &dav.allowed_origins, shared_scope)
}

fn google_dav(base: &str) -> bool {
    reqwest::Url::parse(base).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase)).is_some_and(|h| {
        ["googleapis.com", "googleusercontent.com", "google.com"].iter().any(|d| h == *d || h.ends_with(&format!(".{d}")))
    })
}

/// Synchronize one account. Large collections can continue on a later pass.
pub async fn sync(acct: &Account, paths: &Paths) -> Result<crate::SyncOutcome> {
    if acct.jmap_contacts() { return crate::jmap_contacts::sync(acct, paths).await.map(Into::into); }
    if uses_graph(acct) {
        return sync_graph(acct, paths).await.map(Into::into);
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

fn hint(acct: &Account, e: anyhow::Error) -> anyhow::Error {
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
        let g = graph(acct, paths).await?;
        let st = match entry {
            Some(e) => g.update(&e.url, &e.etag, card).await?,
            None => g.create(&book.url, card).await?,
        };
        let store = Store::open(paths)?;
        store.put_card(book.id, &st.url, &st.etag, &st.data)?;
        return Ok(st.url);
    }
    let c = client(acct, paths, Kind::Contacts).await?;
    let store = Store::open(paths)?;
    let data = card.to_string();
    let (url, etag) = match entry {
        Some(e) => {
            let new = c.put(Kind::Contacts, &e.url, &data, Some(&e.etag)).await?;
            (e.url.clone(), new)
        }
        None => {
            let url = c.new_url(Kind::Contacts, &book.url, &card.uid())?;
            let new = c.put(Kind::Contacts, &url, &data, None).await?;
            (url, new)
        }
    };
    match etag {
        Some(etag) => store.put_card(book.id, &url, &etag, &data)?,
        // Fetch the server copy when a write returns no ETag.
        None => {
            for item in c.fetch(Kind::Contacts, &book.url, std::slice::from_ref(&url)).await? {
                store.put_card(book.id, &item.url, &item.etag, &item.data)?;
            }
        }
    }
    Ok(url)
}

pub async fn delete(acct: &Account, paths: &Paths, entry: &Entry) -> Result<()> {
    if acct.name == LOCAL_PIM { return local_pim::delete_card(paths, entry); }
    if acct.jmap_contacts() { return crate::jmap_contacts::delete(acct, paths, entry).await; }
    if uses_graph(acct) {
        graph(acct, paths).await?.delete(&entry.url, &entry.etag).await?;
        Store::open(paths)?.delete_card(entry.book, &entry.url)?;
        return Ok(());
    }
    let c = client(acct, paths, Kind::Contacts).await?;
    c.delete(&entry.url, Some(&entry.etag)).await?;
    Store::open(paths)?.delete_card(entry.book, &entry.url)?;
    Ok(())
}

pub fn new_uid() -> String {
    let mut h = crate::compose::random_hex(16).unwrap_or_else(|_| format!("{:032x}", jiff::Timestamp::now().as_nanosecond()));
    h.replace_range(12..13, "4");
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// Include contacts-only accounts because a DAV server can also expose calendar homes.
pub fn calendar_servers(cfg: &crate::config::Config) -> Vec<Account> {
    let mut v = crate::calendar::accounts(cfg);
    for a in accounts(cfg) {
        if a.cal.is_none() && !a.jmap_contacts() && !v.iter().any(|b| b.name == a.name) {
            v.push(a);
        }
    }
    v
}

/// Prefer calendar-specific credentials and fall back to the contacts service for legacy setups.
fn calendar_service(acct: &Account) -> Result<Kind> {
    if acct.cal.is_some() {
        return Ok(Kind::Calendars);
    }
    anyhow::ensure!(acct.dav.is_some() && !acct.jmap_contacts(), "account {} has no CalDAV server", acct.name);
    anyhow::ensure!(!uses_graph(acct), "{}: Microsoft 365 calendars are for the calendar app (Graph), not CalDAV", acct.name);
    Ok(Kind::Contacts)
}

/// Discover calendars for a connection check.
pub async fn calendars(acct: &Account, paths: &Paths) -> Result<Vec<thurn_dav::Collection>> {
    if crate::graph_calendar::uses_graph(acct) {
        bail!("{}: Microsoft 365 calendars are for the calendar app (Graph), not CalDAV", acct.name);
    }
    // The contacts credential only goes to the contacts server and its allowed origins.
    match calendar_service(acct)? {
        Kind::Calendars => crate::calendar::client(acct, paths).await?.collections(Kind::Calendars).await,
        Kind::Contacts => client(acct, paths, Kind::Contacts).await?.collections(Kind::Calendars).await.map_err(|e| hint(acct, e)),
    }
}

#[cfg(test)]
mod tests {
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
        assert_eq!(thurn_dav::vcard::parse_all(&data).len(), 2);
        assert_eq!(data.matches("X-CUSTOM:extra").count(), 2);
        assert!(!data.contains("Three"));
        Ok(())
    }

    #[test]
    fn google_dav_hosts() {
        use super::google_dav;
        assert!(google_dav("https://apidata.googleusercontent.com/caldav/v2/me@gmail.com/user"));
        assert!(google_dav("https://www.googleapis.com/carddav/v1/principals/me@gmail.com/"));
        assert!(!google_dav("https://caldav.fastmail.com/"));
        assert!(!google_dav("https://notgoogle.com.example/"));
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
