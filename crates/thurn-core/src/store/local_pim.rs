//! Local collections are authoritative. Their owner never participates in remote
//! discovery or pruning. Check both the row ID and the permanent collection URL
//! because SQLite can reuse IDs after a deletion.
mod archive;
pub(crate) use archive::archive_collections;

use super::{Store, digest};
use crate::{
    Paths,
    model::contact::{Book, Entry},
    model::calendar::{Calendar, Object},
    config::LOCAL_PIM,
};
use anyhow::{Result, ensure};
use rusqlite::params;
use thurn_ical::{ical::Component, vcard::Card};
use uuid::Uuid;

pub fn has_collections(store: &Store) -> Result<bool> {
    Ok(store.db.query_row(
        "SELECT EXISTS(SELECT 1 FROM calendars WHERE account=?1)
             OR EXISTS(SELECT 1 FROM books WHERE account=?1)",
        [LOCAL_PIM],
        |r| r.get(0),
    )?)
}

pub(crate) fn write<T>(paths: &Paths, f: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
    let store = Store::open_index(paths, false)?;
    store.db.pragma_update(None, "synchronous", "FULL")?;
    store.transaction(f)
}

fn name(s: &Store, table: &str, id: Option<i64>, value: &str) -> Result<String> {
    let value = value.trim();
    ensure!(
        !value.is_empty() && !value.chars().any(char::is_control),
        "Enter a name."
    );
    let duplicate: bool = s.db.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE account=?1 AND id IS NOT ?2 AND name=?3 COLLATE NOCASE)"),
        params![LOCAL_PIM, id, value], |r| r.get(0))?;
    ensure!(!duplicate, "That name is already in use on this computer.");
    Ok(value.to_owned())
}

pub fn create_book(paths: &Paths, title: &str) -> Result<i64> {
    write(paths, |s| {
        let title = name(s, "books", None, title)?;
        s.upsert_book(LOCAL_PIM, &format!("local:{}", Uuid::new_v4()), &title)
    })
}

pub fn rename_book(paths: &Paths, book: &Book, title: &str) -> Result<()> {
    write(paths, |s| {
        let title = name(s, "books", Some(book.id), title)?;
        ensure!(
            s.db.execute(
                "UPDATE books SET name=?1 WHERE id=?2 AND account=?3 AND url=?4",
                params![title, book.id, LOCAL_PIM, book.url]
            )? == 1,
            "Address book no longer exists."
        );
        Ok(())
    })
}

pub fn delete_book(paths: &Paths, book: &Book) -> Result<()> {
    write(paths, |s| {
        ensure!(
            s.db.execute(
                "DELETE FROM books WHERE id=?1 AND account=?2 AND url=?3",
                params![book.id, LOCAL_PIM, book.url]
            )? == 1,
            "Address book no longer exists."
        );
        Ok(())
    })
}

#[cfg(test)]
pub(crate) fn create_calendar(paths: &Paths, title: &str, color: &str) -> Result<()> {
    create_collection(paths, title, color, "VEVENT,VTODO").map(drop)
}

pub(crate) fn create_collection(paths: &Paths, title: &str, color: &str, components: &str) -> Result<String> {
    write(paths, |s| {
        let title = name(s, "calendars", None, title)?;
        let url = format!("local:{}", Uuid::new_v4());
        let id = s.upsert_calendar(
            LOCAL_PIM,
            &url,
            &title,
            color,
            false,
            false,
        )?;
        s.set_calendar_components(id, components)?;
        Ok(url)
    })
}

pub(crate) fn set_calendar(paths: &Paths, cal: &Calendar, title: &str, color: &str) -> Result<()> {
    write(paths, |s| {
        let title = name(
            s,
            "calendars",
            Some(cal.id),
            if title.is_empty() { &cal.name } else { title },
        )?;
        ensure!(s.db.execute("UPDATE calendars SET name=?1, color=coalesce(nullif(?2,''),color) WHERE id=?3 AND account=?4 AND url=?5",
            params![title, color, cal.id, LOCAL_PIM, cal.url])? == 1, "Calendar no longer exists.");
        Ok(())
    })
}

pub(crate) fn delete_calendar(paths: &Paths, cal: &Calendar) -> Result<()> {
    write(paths, |s| {
        ensure!(
            s.db.execute(
                "DELETE FROM calendars WHERE id=?1 AND account=?2 AND url=?3",
                params![cal.id, LOCAL_PIM, cal.url]
            )? == 1,
            "Calendar no longer exists."
        );
        s.events_changed();
        Ok(())
    })
}

pub(crate) fn save_card(
    paths: &Paths,
    book: &Book,
    entry: Option<&Entry>,
    card: &Card,
) -> Result<String> {
    write(paths, |s| put_card(s, book, entry, card))
}

/// Commit the entire local import at once so a failed group import cannot orphan its members.
pub fn import_cards(paths: &Paths, book: &Book, cards: Vec<Card>) -> Result<usize> {
    import_reviewed_cards(paths, book, cards.into_iter().map(|c| (None, c)).collect())
}

pub(crate) fn import_reviewed_cards(paths: &Paths, book: &Book, cards: Vec<(Option<Entry>, Card)>) -> Result<usize> {
    ensure!(!cards.is_empty(), "No contacts in the file.");
    write(paths, |s| {
        let total = cards.len();
        for (old, mut card) in cards {
            if card.uid().is_empty() {
                card.set_text("UID", &Uuid::new_v4().to_string());
            }
            put_card(s, book, old.as_ref(), &card)?;
        }
        Ok(total)
    })
}

fn put_card(s: &Store, book: &Book, entry: Option<&Entry>, card: &Card) -> Result<String> {
    let etag = Uuid::new_v4().to_string();
    let data = card.to_string();
    if let Some(e) = entry {
        ensure!(
            e.book == book.id
                && s.db.execute(
                    "UPDATE cards SET data=?1,etag=?2 WHERE book=?3 AND url=?4 AND etag=?5
                 AND EXISTS(SELECT 1 FROM books WHERE id=?3 AND account=?6 AND url=?7)",
                    params![data, etag, book.id, e.url, e.etag, LOCAL_PIM, book.url]
                )? == 1,
            "Contact changed or was deleted. Reopen it and try again."
        );
        return Ok(e.url.clone());
    }
    let uid = card.uid();
    ensure!(!uid.is_empty(), "Missing contact ID.");
    let url = format!("{}/{}.vcf", book.url, digest(uid.as_bytes()));
    ensure!(
        s.db.execute(
            "INSERT INTO cards(book,url,etag,data) SELECT id,?1,?2,?3 FROM books
             WHERE id=?4 AND account=?5 AND url=?6 ON CONFLICT(book,url) DO NOTHING",
            params![url, etag, data, book.id, LOCAL_PIM, book.url]
        )? == 1,
        "Contact already exists or the address book was removed."
    );
    Ok(url)
}

pub(crate) fn delete_card(paths: &Paths, e: &Entry) -> Result<()> {
    write(paths, |s| {
        ensure!(
            s.db.execute(
                "DELETE FROM cards WHERE book=?1 AND url=?2 AND etag=?3
            AND EXISTS(SELECT 1 FROM books WHERE id=?1 AND account=?4)",
                params![e.book, e.url, e.etag, LOCAL_PIM]
            )? == 1,
            "Contact changed or was deleted. Reopen it and try again."
        );
        Ok(())
    })
}

/// Absence must be distinguished from an unreadable resource when undoing a deletion.
pub(crate) fn revision(s: &Store, cal: &Calendar, url: &str) -> Result<Option<String>> {
    use rusqlite::OptionalExtension;
    Ok(s.db.query_row("SELECT etag FROM events WHERE calendar=?1 AND url=?2",
        params![cal.id, url], |row| row.get(0)).optional()?)
}

pub(crate) fn put(s: &Store, cal: &Calendar, old: Option<&Object>, root: &Component) -> Result<String> {
    let etag = Uuid::new_v4().to_string();
    let data = root.to_string();
    if let Some(o) = old {
        ensure!(
            o.calendar == cal.id
                && s.db.execute(
                    "UPDATE events SET data=?1,etag=?2 WHERE calendar=?3 AND url=?4 AND etag=?5
             AND EXISTS(SELECT 1 FROM calendars WHERE id=?3 AND account=?6 AND url=?7)",
                    params![data, etag, cal.id, o.url, o.etag, LOCAL_PIM, cal.url]
                )? == 1,
            "Item changed or was deleted. Reopen it and try again."
        );
        s.events_changed();
        return Ok(o.url.clone());
    }
    let uid = root
        .children
        .iter()
        .find(|c| matches!(c.name.as_str(), "VEVENT" | "VTODO"))
        .map(|e| e.text("UID"))
        .unwrap_or_default();
    ensure!(!uid.is_empty(), "Missing calendar item ID.");
    let url = format!("{}/{}.ics", cal.url, digest(uid.as_bytes()));
    ensure!(
        s.db.execute(
            "INSERT INTO events(calendar,url,etag,data) SELECT id,?1,?2,?3 FROM calendars
         WHERE id=?4 AND account=?5 AND url=?6 ON CONFLICT(calendar,url) DO NOTHING",
            params![url, etag, data, cal.id, LOCAL_PIM, cal.url]
        )? == 1,
        "Item already exists or the calendar was removed."
    );
    s.events_changed();
    Ok(url)
}

pub(crate) fn save_event(
    paths: &Paths,
    cal: &Calendar,
    old: Option<&Object>,
    root: &Component,
) -> Result<String> {
    write(paths, |s| put(s, cal, old, root))
}

pub(crate) fn remove(s: &Store, cal: &Calendar, o: &Object) -> Result<()> {
    ensure!(
        o.calendar == cal.id
            && s.db.execute(
                "DELETE FROM events WHERE calendar=?1 AND url=?2 AND etag=?3
         AND EXISTS(SELECT 1 FROM calendars WHERE id=?1 AND account=?4 AND url=?5)",
                params![cal.id, o.url, o.etag, LOCAL_PIM, cal.url]
            )? == 1,
        "Item changed or was deleted. Reopen it and try again."
    );
    s.events_changed();
    Ok(())
}

pub(crate) fn delete_event(paths: &Paths, cal: &Calendar, o: &Object) -> Result<()> {
    write(paths, |s| remove(s, cal, o))
}

pub(crate) fn move_event(
    paths: &Paths,
    from: &Calendar,
    to: &Calendar,
    o: &Object,
    root: &Component,
) -> Result<String> {
    write(paths, |s| {
        let url = put(s, to, None, root)?;
        remove(s, from, o)?;
        Ok(url)
    })
}

pub(crate) fn split_series(
    paths: &Paths,
    cal: &Calendar,
    o: &Object,
    prefix: &Component,
    next: &Component,
) -> Result<()> {
    write(paths, |s| {
        put(s, cal, Some(o), prefix)?;
        put(s, cal, None, next)?;
        Ok(())
    })
}

// Keep exceptions with their series. Reimporting a UID updates the local copy,
// matching the existing calendar import behaviour.
pub(crate) fn import_calendar(
    paths: &Paths, cal: &Calendar, root: Component, expected: Option<&crate::model::calendar::ImportVersions>,
) -> Result<usize> {
    let mut items = std::collections::BTreeMap::new();
    let zones: Vec<_> = root.children_named("VTIMEZONE").cloned().collect();
    for mut component in root
        .children
        .into_iter()
        .filter(|e| matches!(e.name.as_str(), "VEVENT" | "VTODO"))
    {
        let mut uid = component.text("UID");
        if uid.is_empty() {
            uid = Uuid::new_v4().to_string();
            component.set_text("UID", &uid);
        }
        let item = items.entry(uid).or_insert_with(|| {
            let mut item = Component::calendar();
            item.children.extend(zones.iter().cloned());
            item
        });
        item.children.push(component);
    }
    write(paths, |s| {
        for (uid, item) in &items {
            let url = format!("{}/{}.ics", cal.url, digest(uid.as_bytes()));
            let existing = s.calendar_matches(cal.id, &crate::model::calendar::Lookup::Url(&url))?;
            crate::model::calendar::check_import(expected, uid, existing.first())?;
            put(s, cal, existing.first(), item)?;
        }
        Ok(items.len())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{addressbook, calendar, config::Config};

    fn profile() -> Result<(tempfile::TempDir, Paths, Config)> {
        let dir = tempfile::tempdir()?;
        let paths = Paths {
            data_dir: dir.path().join("data"),
            config_file: dir.path().join("config.toml"),
        };
        let cfg = Config::load_for_setup(&paths.config_file)?;
        Ok((dir, paths, cfg))
    }

    #[test]
    fn local_books_reject_stale_edits_and_partial_imports() -> Result<()> {
        let (_dir, paths, cfg) = profile()?;
        create_book(&paths, "Friends")?;
        let s = Store::open(&paths)?;
        assert!(has_collections(&s)?);
        assert!(addressbook::accounts(&cfg).is_empty());
        let b = &addressbook::books(&s, &cfg)?[0];
        rename_book(&paths, b, "Family")?;
        let mut card = Card::new("one", "Robin");
        save_card(&paths, b, None, &card)?;
        let e = &addressbook::entries(&s, std::slice::from_ref(b))?[0];
        card.set_text("FN", "Alex");
        save_card(&paths, b, Some(e), &card)?;
        assert!(delete_card(&paths, e).is_err());
        assert!(save_card(&paths, b, Some(e), &card).is_err());
        assert!(import_cards(&paths, b, vec![Card::new("two", "Two"), card.clone()]).is_err());
        assert_eq!(s.cards(Some(b.id))?.len(), 1);
        assert_eq!(addressbook::books(&s, &cfg)?[0].name, "Family");
        delete_book(&paths, b)?;
        assert!(s.cards(Some(b.id))?.is_empty());
        assert!(!has_collections(&s)?);
        create_book(&paths, "Friends")?;
        assert!(save_card(&paths, b, None, &card).is_err());
        assert!(delete_book(&paths, b).is_err());
        Ok(())
    }

    #[test]
    fn calendar_import_reviews_series_and_checks_versions_inside_transaction() -> Result<()> {
        use crate::calendar::{parse_ical, review_import};
        let (_dir, paths, cfg) = profile()?;
        create_calendar(&paths, "Test", "")?;
        let s = Store::open(&paths)?;
        let c = &calendar::calendars(&s)?[0];
        let data = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:b\nSUMMARY:Series\nDTSTART:20261210T100000Z\nRRULE:FREQ=DAILY;COUNT=4\nEND:VEVENT\nBEGIN:VEVENT\nUID:b\nRECURRENCE-ID:20261211T100000Z\nDTSTART:20261211T120000Z\nEND:VEVENT\nBEGIN:VEVENT\nUID:bad\nEND:VEVENT\nEND:VCALENDAR";
        let plan = review_import(&s, c, parse_ical(data).unwrap())?;
        assert_eq!(plan.new_count(), 1);
        assert_eq!(plan.skipped.len(), 1);
        assert_eq!(crate::send::block_on(plan.apply(&cfg, &paths))?, 1);
        let with_task = data.replace("END:VCALENDAR", "BEGIN:VTODO\nUID:a\nSUMMARY:Task\nEND:VTODO\nEND:VCALENDAR");
        let plan = review_import(&s, c, parse_ical(&with_task).unwrap())?;
        assert_eq!(plan.replacements, ["Series"]);
        assert_eq!(plan.new_count(), 1);
        let fresh = review_import(&s, c, parse_ical(&data.replace("Series", "Changed")).unwrap())?;
        assert_eq!(fresh.replacements, ["Series → Changed"]);
        crate::send::block_on(fresh.apply(&cfg, &paths))?;
        assert!(crate::send::block_on(plan.apply(&cfg, &paths)).is_err());
        let saved = calendar::export_ics(&s, c)?;
        assert!(saved.contains("Changed") && !saved.contains("VTODO"));
        Ok(())
    }

    #[test]
    fn local_calendar_move_rolls_back_on_stale_version() -> Result<()> {
        let (_dir, paths, cfg) = profile()?;
        create_calendar(&paths, "A", "#abcdef")?;
        create_calendar(&paths, "B", "")?;
        assert!(calendar::accounts(&cfg).is_empty());
        let s = Store::open(&paths)?;
        let cals = calendar::visible_calendars(&s, &cfg)?;
        let (a, b) = (&cals[0], &cals[1]);
        set_calendar(&paths, a, "Plans", "")?;
        let item = calendar::parse_ical("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:u1\r\nDTSTART:20270301T140000Z\r\nSUMMARY:One\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n").unwrap();
        save_event(&paths, a, None, &item)?;
        let stale = &calendar::objects_in(&s, Some(a.id))?[0];
        save_event(&paths, a, Some(stale), &item)?;
        assert!(move_event(&paths, a, b, stale, &item).is_err());
        assert!(s.events(Some(b.id))?.is_empty());
        assert!(delete_event(&paths, a, stale).is_err());
        let fresh = &calendar::objects_in(&s, Some(a.id))?[0];
        move_event(&paths, a, b, fresh, &item)?;
        assert!(s.events(Some(a.id))?.is_empty());
        assert_eq!(s.events(Some(b.id))?.len(), 1);
        delete_calendar(&paths, b)?;
        assert!(s.events(None)?.is_empty());
        let plans = &calendar::visible_calendars(&s, &cfg)?[0];
        assert_eq!((&*plans.name, &*plans.color), ("Plans", "#abcdef"));
        Ok(())
    }

    #[test]
    fn removing_remote_account_does_not_purge_local_collections() -> Result<()> {
        let (_dir, paths, _) = profile()?;
        std::fs::write(
            &paths.config_file,
            "[[account]]\nname='remote'\n[[account.identity]]\naddress='me@example.org'\n[account.imap]\nhost='localhost'\nuser='me'\n[account.auth]\nmethod='password'\n[account.cal]\n[account.dav]\n",
        )?;
        create_calendar(&paths, "Personal", "")?;
        create_book(&paths, "Personal")?;
        let s = Store::open(&paths)?;
        s.upsert_calendar("remote", "/events", "Personal", "", false, false)?;
        s.upsert_book("remote", "/cards", "Personal")?;
        let (cfg, _, _) = crate::accounts::remove_account(&paths, "remote", true)?;
        assert_eq!(s.calendars()?.len(), 1);
        assert_eq!(s.books()?.len(), 1);
        assert!(calendar::visible_calendars(&s, &cfg)?[0].is_local());
        assert_eq!(addressbook::books(&s, &cfg)?[0].account, LOCAL_PIM);
        Ok(())
    }
}
