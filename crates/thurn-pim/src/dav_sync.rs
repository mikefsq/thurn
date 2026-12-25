//! Commit one verified CardDAV or CalDAV change set with its collection state.
use crate::store::{DavState, Store};
use anyhow::{Result, ensure};
use std::collections::{HashMap, HashSet};
use thurn_net::dav::{Client, Collection, Delta, Item, Kind};

struct Snapshot {
    state: DavState,
    etags: HashMap<String, String>,
}

struct Changes {
    delta: Delta,
    items: Vec<Item>,
    vanished: Vec<String>,
    cont: String,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SyncOutcome {
    pub changes: usize,
    pub pending_pages: usize,
}

impl From<usize> for SyncOutcome {
    fn from(changes: usize) -> Self { Self { changes, ..Self::default() } }
}

impl std::fmt::Display for SyncOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} changes", self.changes)?;
        if self.pending_pages > 0 { f.write_str(", continuing at next sync")?; }
        Ok(())
    }
}

impl SyncOutcome {
    // A partially synced collection cannot be converted into a local archive.
    pub fn complete(self) -> Result<usize> {
        ensure!(self.pending_pages == 0, "{self}");
        Ok(self.changes)
    }
}

trait SyncSource {
    async fn step(&self, token: Option<&str>) -> Result<Delta>;
    async fn listing(&self) -> Result<Delta>;
    async fn fetch(&self, urls: &[String]) -> Result<(Vec<Item>, Vec<String>)>;
}

impl SyncSource for (&Client, Kind, &str) {
    async fn step(&self, token: Option<&str>) -> Result<Delta> { self.0.sync_step(self.2, token).await }
    async fn listing(&self) -> Result<Delta> { self.0.listing(self.2).await }
    async fn fetch(&self, urls: &[String]) -> Result<(Vec<Item>, Vec<String>)> {
        self.0.fetch_changes(self.1, self.2, urls).await
    }
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Chain {
    seen: Vec<u64>,
    empty: u8,
}

fn continuation(state: &DavState, page: &Delta) -> Result<Option<String>> {
    use sha2::{Digest, Sha256};
    let hash = |s: &str| u64::from_be_bytes(Sha256::digest(s)[..8].try_into().unwrap());
    let mut chain: Chain = if state.cont.is_empty() { Chain::default() } else { serde_json::from_str(&state.cont)? };
    let token = page.token.as_deref().ok_or_else(|| anyhow::anyhow!("Missing DAV continuation token"))?;
    chain.empty = if page.changed.is_empty() && page.gone.is_empty() { chain.empty.saturating_add(1) } else { 0 };
    if chain.empty >= 3 || chain.seen.len() >= 1024 || token == state.token || chain.seen.contains(&hash(token)) {
        return Ok(None);
    }
    chain.seen.push(hash(&state.token));
    Ok(Some(serde_json::to_string(&chain)?))
}

pub(crate) async fn collection(client: &Client, store: &Store, kind: Kind, id: i64, col: &Collection, outcome: &mut SyncOutcome) -> Result<()> {
    run(&(client, kind, col.url.as_str()), store, kind, id, col, 200, outcome).await
}

async fn run(source: &impl SyncSource, store: &Store, kind: Kind, id: i64, col: &Collection, budget: usize, outcome: &mut SyncOutcome) -> Result<()> {
    let mut state = store.dav_state(kind, id)?;
    if !state.listing && state.cont.is_empty() && !col.ctag.is_empty() && col.ctag == state.ctag
        && (col.sync_token.is_empty() || col.sync_token == state.token) {
        log::debug!("DAV {kind:?} collection {id}: skip; reason=unchanged collection state");
        return Ok(());
    }
    let start = std::time::Instant::now();
    let mut collisions = 0;
    let mut pages = 0;
    loop {
        let previous = Snapshot { state, etags: store.dav_etags(kind, id)? };
        let token = &previous.state.token;
        let mut delta = source.step((!token.is_empty()).then_some(token)).await?;
        let mut cont = String::new();
        if delta.truncated {
            match continuation(&previous.state, &delta)? {
                Some(next) => cont = next,
                None => {
                    log::warn!("DAV continuation made no progress, requesting a complete listing");
                    delta = source.listing().await?;
                }
            }
        }
        let want: Vec<_> = delta.changed.iter()
            .filter(|(url, etag)| previous.etags.get(url) != Some(etag))
            .map(|(url, _)| url.clone()).collect();
        let reason = if token.is_empty() { "no sync token" } else if delta.complete { "listing fallback" } else { "saved sync token" };
        log::debug!("DAV {kind:?} collection {id}: reason={reason} page={} entries={} etag_hits={} requested={} removed={}",
            pages + 1, delta.changed.len(), delta.changed.len()-want.len(), want.len(), delta.gone.len());
        let (items, vanished) = source.fetch(&want).await?;
        let more = delta.truncated;
        let Some(changed) = apply(store, kind, id, &col.ctag, previous, Changes { delta, items, vanished, cont })? else {
            // Re-read from the winning cursor. Never reuse the fetched bodies
            // or the removals calculated against the old local ETags.
            collisions += 1;
            ensure!(collisions < 3, "Collection changed locally during DAV sync. Retry the sync.");
            state = store.dav_state(kind, id)?;
            continue;
        };
        pages += 1;
        outcome.changes += changed;
        if !more { break; }
        if pages >= budget || start.elapsed().as_secs() >= 300 {
            outcome.pending_pages += pages;
            break;
        }
        state = store.dav_state(kind, id)?;
    }
    Ok(())
}

fn apply(store: &Store, kind: Kind, id: i64, ctag: &str, previous: Snapshot, changes: Changes) -> Result<Option<usize>> {
    let Changes { delta, items, vanished, cont } = changes;
    let mut gone: HashSet<_> = delta.gone.into_iter().chain(vanished).collect();
    // Only complete replacement listings can prune by comparing this page alone.
    // Paged initial syncs use a generation that survives across transactions.
    let initial = delta.token.is_some() && previous.state.token.is_empty();
    if delta.complete && !initial {
        let listed: HashSet<_> = delta.changed.iter().map(|(url, _)| url).collect();
        gone.extend(previous.etags.keys().filter(|url| !listed.contains(url)).cloned());
    }
    store.transaction(|s| {
        let current = s.dav_state(kind, id)?;
        if current != previous.state {
            if !delta.truncated && !current.listing && current.cont.is_empty() && !current.token.is_empty()
                && delta.token.as_ref() == Some(&current.token) {
                return Ok(Some(0));
            }
            // A reset can mean access was revoked. Rediscover privileges first.
            ensure!(current != DavState::default(), "DAV collection reset during sync. Refresh the account.");
            return Ok(None);
        }
        if s.dav_etags(kind, id)? != previous.etags {
            return Ok(None);
        }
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
        let mut state = previous.state;
        if initial {
            state.listing_gen += 1;
            state.listing = true;
        }
        if state.listing && delta.token.is_some() {
            n += s.mark_listing(kind, id, state.listing_gen, &delta.changed, !delta.truncated)?;
        }
        state.listing &= delta.truncated;
        state.token = delta.token.unwrap_or_default();
        state.cont = cont;
        state.ctag = if delta.truncated { String::new() } else { ctag.into() };
        s.set_dav_progress(kind, id, &state)?;
        Ok(Some(n))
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
                    complete: true, truncated: false,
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
                        vanished: vec![], cont: String::new(),
                    },
                )
            };
            let table = if kind == Kind::Contacts { "books" } else { "calendars" };
            db.execute_batch(&format!(
                "CREATE TRIGGER fail_sync BEFORE UPDATE OF token ON {table}
                                       BEGIN SELECT RAISE(ABORT, 'sync failure'); END"
            ))?;
            assert!(commit().is_err());
            assert_eq!(store.dav_state(kind, a)?, DavState { ctag: "c0".into(), token: "s0".into(), ..Default::default() });
            assert_eq!(store.dav_etags(kind, a)?, HashMap::from([("/shared/old".into(), "old".into())]));
            db.execute_batch("DROP TRIGGER fail_sync")?;
            assert_eq!(commit()?, Some(2));
            assert_eq!(store.dav_state(kind, a)?, DavState { ctag: "c1".into(), token: "s1".into(), ..Default::default() });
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

#[cfg(test)]
mod recovery {
    use super::*;

    #[tokio::test]
    async fn overlapping_refresh_discards_stale_deletes_and_resumes_from_winner() -> Result<()> {
        struct Race<'a> { writer: &'a Store, id: i64, same: bool }
        impl SyncSource for Race<'_> {
            async fn step(&self, token: Option<&str>) -> Result<Delta> {
                if token == Some("old") {
                    self.writer.put_event(self.id, "task", "edited", "keep")?;
                    self.writer.set_calendar_state(self.id, "current", "winner")?;
                    let token = if self.same { "winner" } else { "stale" };
                    return Ok(Delta { token: Some(token.into()), gone: vec!["task".into()], ..Default::default() });
                }
                assert!(!self.same);
                assert_eq!(token, Some("winner"));
                Ok(Delta { token: Some("next".into()), ..Default::default() })
            }
            async fn listing(&self) -> Result<Delta> { unreachable!() }
            async fn fetch(&self, urls: &[String]) -> Result<(Vec<Item>, Vec<String>)> {
                assert!(urls.is_empty());
                Ok((vec![], vec![]))
            }
        }
        let (_dir, ctx, store, ..) = crate::sync::testing::fixture();
        let writer = Store::open(&ctx.paths)?;
        let id = store.upsert_calendar("test", "/tasks/", "Tasks", "", false, false)?;
        for same in [true, false] {
            store.set_calendar_state(id, "before", "old")?;
            let mut result = SyncOutcome::default();
            run(&Race { writer: &writer, id, same }, &store, Kind::Calendars, id, &Collection::default(), 1, &mut result).await?;
            assert_eq!(result.complete()?, 0);
            assert_eq!(store.dav_state(Kind::Calendars, id)?.token, if same { "winner" } else { "next" });
            assert_eq!(store.dav_etags(Kind::Calendars, id)?["task"], "edited");
        }
        Ok(())
    }

    struct Page<'a> {
        from: Option<&'a str>,
        to: &'a str,
        changes: &'a [&'a str],
        more: bool,
        fallback: bool,
    }

    impl SyncSource for Page<'_> {
        async fn step(&self, token: Option<&str>) -> Result<Delta> {
            assert_eq!(token, self.from);
            if self.to.is_empty() {
                return self.listing().await;
            }
            Ok(Delta {
                token: Some(self.to.into()),
                truncated: self.more,
                complete: token.is_none() && !self.more,
                changed: self
                    .changes
                    .iter()
                    .filter(|u| !u.starts_with('-'))
                    .map(|u| (u.to_string(), "e".into()))
                    .collect(),
                gone: self.changes.iter().filter_map(|u| u.strip_prefix('-').map(str::to_owned)).collect(),
            })
        }
        async fn listing(&self) -> Result<Delta> {
            ensure!(self.fallback, "listing failed");
            Ok(Delta { complete: true, changed: vec![("listed".into(), "e".into())], ..Default::default() })
        }
        async fn fetch(&self, urls: &[String]) -> Result<(Vec<Item>, Vec<String>)> {
            ensure!(!urls.iter().any(|u| u == "fail"), "fetch interrupted");
            assert!(!urls.iter().any(|u| u == "unchanged"));
            Ok((
                urls.iter()
                    .filter(|u| *u != "vanish")
                    .map(|u| Item { url: u.clone(), etag: "e".into(), data: "data".into() })
                    .collect(),
                urls.iter().filter(|u| *u == "vanish").cloned().collect(),
            ))
        }
    }

    #[tokio::test]
    async fn restart_mid_listing_preserves_local_edits_then_incremental_deletes_and_recreates() -> Result<()> {
        for kind in [Kind::Contacts, Kind::Calendars] {
            let (_dir, ctx, store, _, _, _) = crate::sync::testing::fixture();
            let id = match kind {
                Kind::Contacts => store.upsert_book("a", "/", "book")?,
                Kind::Calendars => store.upsert_calendar("a", "/", "cal", "", false, false)?,
            };
            let save = |s: &Store, url| match kind {
                Kind::Contacts => s.put_card(id, url, "e", "data"),
                Kind::Calendars => s.put_event(id, url, "e", "data"),
            };
            save(&store, "unchanged")?;
            save(&store, "stale")?;
            let col = Collection { ctag: "final".into(), ..Default::default() };
            let mut result = SyncOutcome::default();
            run(
                &Page { from: None, to: "1", changes: &["a", "unchanged"], more: true, fallback: false },
                &store,
                kind,
                id,
                &col,
                1,
                &mut result,
            )
            .await?;
            assert_eq!(result.pending_pages, 1);
            assert!(result.complete().is_err());
            let saved = store.dav_state(kind, id)?;
            assert!(saved.listing && saved.ctag.is_empty() && !saved.cont.is_empty());
            assert!(store.dav_etags(kind, id)?.contains_key("stale"));
            drop(store);
            let store = Store::open(&ctx.paths)?;
            save(&store, "local")?;
            let mut result = SyncOutcome::default();
            let mut page = Page { from: Some("1"), to: "1", changes: &["fail"], more: false, fallback: false };
            assert!(run(&page, &store, kind, id, &col, 1, &mut result).await.is_err());
            assert_eq!(store.dav_state(kind, id)?, saved);
            page.changes = &["b", "vanish"];
            run(&page, &store, kind, id, &col, 1, &mut result).await?;
            assert_eq!(
                store.dav_etags(kind, id)?,
                ["a", "b", "unchanged", "local"].into_iter().map(|u| (u.into(), "e".into())).collect()
            );
            let state = store.dav_state(kind, id)?;
            assert_eq!(state.ctag, "final");
            assert!(!state.listing && state.cont.is_empty());
            let col = Collection { ctag: "incremental".into(), ..Default::default() };
            for (from, to, changes, more) in [("1", "2", "-a", true), ("2", "3", "a", true), ("3", "3", "-b", false)] {
                let page = Page { from: Some(from), to, changes: &[changes], more, fallback: false };
                run(&page, &store, kind, id, &col, 1, &mut result).await?;
                assert_eq!(store.dav_etags(kind, id)?.contains_key("a"), from != "1");
                assert_eq!(store.dav_state(kind, id)?.ctag, if more { "" } else { "incremental" });
            }
            assert!(!store.dav_etags(kind, id)?.contains_key("b"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn cycles_and_empty_pages_fall_back_only_to_validated_listings() -> Result<()> {
        for kind in [Kind::Contacts, Kind::Calendars] {
            for (empty, invalid) in [(true, false), (false, false), (false, true)] {
                let (_dir, ctx, s, _, _, _) = crate::sync::testing::fixture();
                let id = match kind {
                    Kind::Contacts => s.upsert_book("a", "/", "book")?,
                    Kind::Calendars => s.upsert_calendar("a", "/", "cal", "", false, false)?,
                };
                match kind {
                    Kind::Contacts => s.put_card(id, "old", "e", "old")?,
                    Kind::Calendars => s.put_event(id, "old", "e", "old")?,
                }
                let mut result = SyncOutcome::default();
                let col = Collection::default();
                let mut page = Page {
                    from: None,
                    to: "1",
                    changes: if empty { &[] } else { &["new"] },
                    more: true,
                    fallback: false,
                };
                run(&page, &s, kind, id, &col, 1, &mut result).await?;
                page.from = Some("1");
                page.to = "2";
                run(&page, &s, kind, id, &col, 1, &mut result).await?;
                let saved = s.dav_state(kind, id)?;
                drop(s);
                let s = Store::open(&ctx.paths)?;
                page.from = Some("2");
                page.to = if invalid {
                    ""
                } else if empty {
                    "3"
                } else {
                    "1"
                };
                assert!(run(&page, &s, kind, id, &col, 1, &mut result).await.is_err());
                assert_eq!(s.dav_state(kind, id)?, saved);
                assert!(s.dav_etags(kind, id)?.contains_key("old"));
                page.fallback = true;
                run(&page, &s, kind, id, &col, 1, &mut result).await?;
                assert_eq!(s.dav_etags(kind, id)?, HashMap::from([("listed".into(), "e".into())]));
                let state = s.dav_state(kind, id)?;
                assert!(state.token.is_empty() && state.cont.is_empty() && !state.listing);
                page = Page { from: None, to: "fresh", changes: &["fresh"], more: true, fallback: false };
                run(&page, &s, kind, id, &col, 1, &mut result).await?;
                assert!(s.dav_state(kind, id)?.listing_gen > saved.listing_gen);
                match kind {
                    Kind::Contacts => s.drop_books("a", &[])?,
                    Kind::Calendars => s.drop_calendars("a", &[])?,
                }
                assert!(s.dav_state(kind, id).is_err());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn two_hundred_page_budget_resumes_and_accepts_unchanged_final_token() -> Result<()> {
        struct Large;
        impl SyncSource for Large {
            async fn step(&self, token: Option<&str>) -> Result<Delta> {
                let n: usize = token.unwrap_or("0").parse()?;
                if n == 250 {
                    return Ok(Delta { token: Some("250".into()), ..Default::default() });
                }
                Ok(Delta {
                    token: Some((n + 1).to_string()),
                    truncated: true,
                    changed: vec![(format!("/item-{n}"), "reported".into())],
                    ..Default::default()
                })
            }
            async fn listing(&self) -> Result<Delta> {
                panic!("unexpected fallback")
            }
            async fn fetch(&self, urls: &[String]) -> Result<(Vec<Item>, Vec<String>)> {
                // MULTIGET may already have a newer revision than REPORT.
                Ok((urls.iter().map(|u| Item { url: u.clone(), etag: "newer".into(), data: u.clone() }).collect(), vec![]))
            }
        }
        let (_dir, ctx, s, _, _, _) = crate::sync::testing::fixture();
        for kind in [Kind::Contacts, Kind::Calendars] {
            let id = match kind {
                Kind::Contacts => s.upsert_book("a", "/", "book")?,
                Kind::Calendars => s.upsert_calendar("a", "/", "cal", "", false, false)?,
            };
            let col = Collection { ctag: "finished".into(), ..Default::default() };
            let mut result = SyncOutcome::default();
            run(&Large, &s, kind, id, &col, 200, &mut result).await?;
            assert_eq!(result.pending_pages, 200);
            assert_eq!(result.to_string(), "200 changes, continuing at next sync");
            assert!(result.complete().is_err());
            let state = s.dav_state(kind, id)?;
            assert_eq!(state.token, "200");
            assert!(state.listing && state.ctag.is_empty());
            let reader = Store::open(&ctx.paths)?;
            let mut result = SyncOutcome::default();
            run(&Large, &reader, kind, id, &col, 200, &mut result).await?;
            assert_eq!(result.complete()?, 50);
            let other = match kind {
                Kind::Contacts => s.upsert_book("b", "/", "book")?,
                Kind::Calendars => s.upsert_calendar("b", "/", "cal", "", false, false)?,
            };
            let mut uninterrupted = SyncOutcome::default();
            run(&Large, &s, kind, other, &col, 300, &mut uninterrupted).await?;
            assert_eq!(uninterrupted.complete()?, 250);
            let actual = s.dav_etags(kind, id)?;
            assert_eq!(actual.len(), 250);
            assert!(actual.values().all(|e| e == "newer"));
            assert_eq!(actual, s.dav_etags(kind, other)?);
            assert_eq!(s.dav_state(kind, id)?, s.dav_state(kind, other)?);
            let state = s.dav_state(kind, id)?;
            assert_eq!(state.token, "250");
            assert_eq!(state.ctag, "finished");
            assert!(!state.listing && state.cont.is_empty());
        }
        Ok(())
    }
}
