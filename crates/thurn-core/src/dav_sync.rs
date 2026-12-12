//! Commit one verified CardDAV or CalDAV change set with its collection state.
use crate::store::{DavState, Store};
use anyhow::{Result, ensure};
use std::collections::{HashMap, HashSet};
use thurn_dav::{Client, Collection, Delta, Item, Kind};

struct Snapshot {
    state: DavState,
    etags: HashMap<String, String>,
}

struct Changes {
    delta: Delta,
    items: Vec<Item>,
    vanished: Vec<String>,
}

pub(crate) async fn collection(client: &Client, store: &Store, kind: Kind, id: i64, col: &Collection) -> Result<usize> {
    let state = store.dav_state(kind, id)?;
    if !col.ctag.is_empty() && col.ctag == state.ctag && (col.sync_token.is_empty() || col.sync_token == state.token) {
        return Ok(0);
    }
    let previous = Snapshot {
        state,
        etags: store.dav_etags(kind, id)?,
    };
    let token = &previous.state.token;
    let delta = client.changes(&col.url, (!token.is_empty()).then_some(token)).await?;
    let want: Vec<_> = delta
        .changed
        .iter()
        .filter(|(url, etag)| previous.etags.get(url) != Some(etag))
        .map(|(url, _)| url.clone())
        .collect();
    let (items, vanished) = client.fetch_changes(kind, &col.url, &want).await?;
    apply(store, kind, id, &col.ctag, previous, Changes { delta, items, vanished })
}

fn apply(store: &Store, kind: Kind, id: i64, ctag: &str, previous: Snapshot, changes: Changes) -> Result<usize> {
    let Changes { delta, items, vanished } = changes;
    let mut gone: HashSet<_> = delta.gone.into_iter().chain(vanished).collect();
    if delta.complete {
        let listed: HashSet<_> = delta.changed.iter().map(|(url, _)| url).collect();
        gone.extend(previous.etags.keys().filter(|url| !listed.contains(url)).cloned());
    }
    store.transaction(|s| {
        ensure!(
            s.dav_state(kind, id)? == previous.state && s.dav_etags(kind, id)? == previous.etags,
            "Collection changed locally during DAV sync. Retry the sync."
        );
        let mut n = items.len();
        for item in items {
            match kind {
                Kind::Contacts => s.put_card(id, &item.url, &item.etag, &item.data)?,
                Kind::Calendars => s.put_event(id, &item.url, &item.etag, &item.data)?,
            }
        }
        for url in gone {
            n += match kind {
                Kind::Contacts => s.delete_card(id, &url)?,
                Kind::Calendars => s.delete_event(id, &url)?,
            } as usize;
        }
        let token = delta.token.as_deref().unwrap_or("");
        match kind {
            Kind::Contacts => s.set_book_state(id, ctag, token)?,
            Kind::Calendars => s.set_calendar_state(id, ctag, token)?,
        }
        Ok(n)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Paths;

    #[test]
    fn failed_sync_rolls_back_and_shared_urls_stay_in_their_collections() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths {
            config_file: dir.path().join("config.toml"),
            data_dir: dir.path().into(),
        };
        let store = Store::open(&paths)?;
        let db = rusqlite::Connection::open(paths.db())?;
        for kind in [Kind::Contacts, Kind::Calendars] {
            let create = |account| match kind {
                Kind::Contacts => store.upsert_book(account, "/shared/", "Shared"),
                Kind::Calendars => store.upsert_calendar(account, "/shared/", "Shared", "", false, false),
            };
            let a = create("a")?;
            let b = create("b")?;
            for id in [a, b] {
                match kind {
                    Kind::Contacts => {
                        store.put_card(id, "/shared/old", "old", "card")?;
                        store.set_book_state(id, "c0", "s0")?;
                    }
                    Kind::Calendars => {
                        store.put_event(id, "/shared/old", "old", "event")?;
                        store.set_calendar_state(id, "c0", "s0")?;
                    }
                }
            }
            let commit = || {
                let previous = Snapshot {
                    state: store.dav_state(kind, a)?,
                    etags: store.dav_etags(kind, a)?,
                };
                let delta = Delta {
                    token: Some("s1".into()),
                    complete: true,
                    changed: vec![("/shared/new".into(), "new".into())],
                    gone: vec![],
                };
                let item = Item {
                    url: "/shared/new".into(),
                    etag: "new".into(),
                    data: "new data".into(),
                };
                apply(
                    &store,
                    kind,
                    a,
                    "c1",
                    previous,
                    Changes {
                        delta,
                        items: vec![item],
                        vanished: vec![],
                    },
                )
            };
            let table = if kind == Kind::Contacts { "books" } else { "calendars" };
            db.execute_batch(&format!(
                "CREATE TRIGGER fail_sync BEFORE UPDATE OF token ON {table}
                                       BEGIN SELECT RAISE(ABORT, 'sync failure'); END"
            ))?;
            assert!(commit().is_err());
            assert_eq!(store.dav_state(kind, a)?, DavState { ctag: "c0".into(), token: "s0".into() });
            assert_eq!(store.dav_etags(kind, a)?, HashMap::from([("/shared/old".into(), "old".into())]));
            db.execute_batch("DROP TRIGGER fail_sync")?;
            assert_eq!(commit()?, 2);
            assert_eq!(store.dav_state(kind, a)?, DavState { ctag: "c1".into(), token: "s1".into() });
            assert_eq!(store.dav_etags(kind, a)?, HashMap::from([("/shared/new".into(), "new".into())]));
            assert_eq!(store.dav_etags(kind, b)?, HashMap::from([("/shared/old".into(), "old".into())]));
        }
        Ok(())
    }

    #[test]
    fn migration_resets_old_cache_once_and_keeps_collections() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths {
            config_file: dir.path().join("config.toml"),
            data_dir: dir.path().into(),
        };
        let s = Store::open(&paths)?;
        let book = s.upsert_book("a", "/b", "Contacts")?;
        let calendar = s.upsert_calendar("a", "/c", "Calendar", "", false, false)?;
        s.set_book_state(book, "old", "old")?;
        s.set_calendar_state(calendar, "old", "old")?;
        drop(s);
        rusqlite::Connection::open(paths.db())?.execute_batch(
            "DELETE FROM migrations WHERE name = 'collection-scoped-dav-cache';
             DROP TABLE cards;
             DROP TABLE events;
             CREATE TABLE cards (id INTEGER PRIMARY KEY, book INTEGER, url TEXT UNIQUE, etag TEXT, data TEXT);
             CREATE TABLE events (id INTEGER PRIMARY KEY, calendar INTEGER, url TEXT UNIQUE, etag TEXT, data TEXT);
             INSERT INTO cards VALUES (1,1,'/old','etag','card');
             INSERT INTO events VALUES (1,1,'/old','etag','event');",
        )?;
        let s = Store::open(&paths)?;
        assert_eq!(s.dav_state(Kind::Contacts, book)?, Default::default());
        assert_eq!(s.dav_state(Kind::Calendars, calendar)?, Default::default());
        assert!(s.cards(None)?.is_empty() && s.events(None)?.is_empty());
        s.put_card(book, "/new", "new", "new card")?;
        s.put_event(calendar, "/new", "new", "new event")?;
        drop(s);
        let s = Store::open(&paths)?;
        assert_eq!(s.cards(Some(book))?[0].data, "new card");
        assert_eq!(s.events(Some(calendar))?[0].data, "new event");
        Ok(())
    }
}
