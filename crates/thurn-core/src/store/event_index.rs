//! Derived calendar data. One resource can contain several UIDs, a series and
//! its exceptions, or both events and tasks. Keep the original resource intact.
use super::{ObjectRow, Store};
use crate::model::calendar::{self, Lookup, Object, When};
use anyhow::Result;
use rusqlite::{Connection, params};

// Plain SQL triggers also catch writes by an older schema-7 client. The writer
// normally drains the queue in the same transaction as the object change.
pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS event_components (
    event_id INTEGER NOT NULL REFERENCES events(id) ON DELETE CASCADE,
    ordinal INTEGER NOT NULL,
    calendar INTEGER NOT NULL,
    kind TEXT NOT NULL,
    uid TEXT NOT NULL,
    summary TEXT NOT NULL COLLATE NOCASE,
    organizer TEXT NOT NULL COLLATE NOCASE,
    starts INTEGER,
    ends INTEGER,
    all_day INTEGER NOT NULL,
    recurring INTEGER NOT NULL,
    recurrence_id INTEGER,
    PRIMARY KEY(event_id, ordinal)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS components_by_uid ON event_components(calendar,uid,kind);
CREATE INDEX IF NOT EXISTS components_by_title ON event_components(calendar,summary,kind);
CREATE INDEX IF NOT EXISTS components_by_organizer ON event_components(calendar,organizer);
CREATE INDEX IF NOT EXISTS components_by_time ON event_components(calendar,kind,recurring,ends,starts);
CREATE TABLE IF NOT EXISTS task_ops (
    op TEXT PRIMARY KEY, account TEXT NOT NULL, list_id TEXT NOT NULL,
    task_uid TEXT NOT NULL, address TEXT NOT NULL, revision TEXT NOT NULL,
    original TEXT, draft TEXT, state TEXT NOT NULL, lease INTEGER NOT NULL DEFAULT 0,
    CHECK(original IS NOT NULL OR draft IS NOT NULL)
);
CREATE UNIQUE INDEX IF NOT EXISTS task_in_flight ON task_ops(list_id,address) WHERE state IN ('pending','sending');
CREATE INDEX IF NOT EXISTS task_ops_by_account ON task_ops(account,list_id);
CREATE TABLE IF NOT EXISTS task_bindings (
    list_id TEXT NOT NULL, address TEXT NOT NULL, uid TEXT NOT NULL, task_id TEXT NOT NULL, account TEXT NOT NULL,
    PRIMARY KEY(list_id,address,uid)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS task_delivery (
    op TEXT PRIMARY KEY REFERENCES task_ops(op) ON DELETE CASCADE,
    destination TEXT, prerequisite TEXT REFERENCES task_ops(op) ON DELETE SET NULL,
    attempts INTEGER NOT NULL DEFAULT 0, retry_at INTEGER NOT NULL DEFAULT 0,
    receipt TEXT, undo_of TEXT UNIQUE
);
INSERT OR IGNORE INTO task_delivery(op) SELECT op FROM task_ops;
CREATE INDEX IF NOT EXISTS task_dependents ON task_delivery(prerequisite);
CREATE TABLE IF NOT EXISTS task_history (
    op TEXT PRIMARY KEY, account TEXT NOT NULL, list_id TEXT NOT NULL, uid TEXT NOT NULL,
    address TEXT NOT NULL, revision TEXT NOT NULL, original TEXT, confirmed TEXT,
    source TEXT, saved INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE TABLE IF NOT EXISTS task_index (
    event_id INTEGER NOT NULL, ordinal INTEGER NOT NULL, calendar INTEGER NOT NULL,
    parent_uid TEXT, status TEXT NOT NULL, starts TEXT, due TEXT, planned TEXT, sort_order INTEGER,
    PRIMARY KEY(event_id,ordinal),
    FOREIGN KEY(event_id,ordinal) REFERENCES event_components(event_id,ordinal) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS tasks_by_parent ON task_index(calendar,parent_uid,sort_order);
CREATE INDEX IF NOT EXISTS tasks_by_state ON task_index(calendar,status,due);
CREATE INDEX IF NOT EXISTS tasks_by_start ON task_index(calendar,starts);
CREATE INDEX IF NOT EXISTS tasks_by_plan ON task_index(calendar,planned);
CREATE TABLE IF NOT EXISTS pending_event_index (
    event_id INTEGER PRIMARY KEY REFERENCES events(id) ON DELETE CASCADE
);
CREATE TRIGGER IF NOT EXISTS index_event_insert AFTER INSERT ON events BEGIN
    INSERT INTO pending_event_index VALUES (new.id);
END;
CREATE TRIGGER IF NOT EXISTS index_event_update AFTER UPDATE OF data,calendar ON events
WHEN new.data IS NOT old.data OR new.calendar IS NOT old.calendar BEGIN
    DELETE FROM event_components WHERE event_id=new.id;
    INSERT INTO pending_event_index VALUES (new.id) ON CONFLICT DO NOTHING;
END;";

pub(super) fn flush(db: &Connection) -> Result<()> {
    debug_assert!(!db.is_autocommit());
    let mut pending = db.prepare_cached(
        "SELECT e.id,e.calendar,e.data FROM pending_event_index p CROSS JOIN events e ON e.id=p.event_id",
    )?;
    let mut rows = pending.query([])?;
    let mut insert = db.prepare_cached(
        "INSERT INTO event_components(event_id,ordinal,calendar,kind,uid,summary,organizer,
            starts,ends,all_day,recurring,recurrence_id) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
    )?;
    let mut changed = false;
    while let Some(row) = rows.next()? {
        changed = true;
        let id: i64 = row.get(0)?;
        let cal: i64 = row.get(1)?;
        let Some(root) = calendar::parse_ical(row.get_ref(2)?.as_str()?) else {
            continue;
        };
        for (i, component) in root.children.iter().enumerate() {
            if !matches!(component.name.as_str(), "VEVENT" | "VTODO") {
                continue;
            }
            let span = calendar::span(component);
            let all_day = matches!(span, Some((When::Date(_), _)));
            let starts = span.map(|(start, _)| calendar::key(start));
            let ends = if component.name == "VTODO" {
                component.get("DUE").and_then(calendar::when_of)
            } else {
                span.map(|(start, length)| {
                    let seconds = if all_day {
                        (length.as_hours() / 24).max(1) * 86400
                    } else {
                        length.as_secs()
                    };
                    calendar::key(start).saturating_add(seconds)
                })
            };
            let organizer = component
                .get("ORGANIZER")
                .map(crate::model::invite::Person::of)
                .map(|p| p.email)
                .unwrap_or_default();
            insert.execute(params![
                id,
                i as i64,
                cal,
                component.name,
                component.text("UID"),
                component.text("SUMMARY"),
                organizer,
                starts,
                ends,
                all_day,
                component.get("RRULE").is_some() || component.get("RDATE").is_some(),
                component.get("RECURRENCE-ID").and_then(calendar::when_of),
            ])?;
            if component.name == "VTODO" {
                let value = |key| component.get(key).map(|p| p.value.clone());
                db.prepare_cached("INSERT INTO task_index VALUES (?,?,?,?,?,?,?,?,?)")?.execute(params![
                    id,i as i64,cal,calendar::task_parent(component),calendar::task_status(component),
                    value("DTSTART"),value("DUE"),value("X-THURN-PLANNED-V1"),
                    component.text("X-APPLE-SORT-ORDER").parse::<i64>().ok()
                ])?;
            }
        }
    }
    if changed {
        db.execute("DELETE FROM pending_event_index", [])?;
    }
    Ok(())
}

impl Store {
    /// Read the exact version selected in the UI, before display-time TZID
    /// substitution. A detached exception in another resource also makes a
    /// whole-task change unsafe.
    pub(crate) fn task_source(&self, calendar: i64, url: &str, etag: &str, uid: &str) -> Result<Object> {
        use anyhow::{Context, ensure};
        use rusqlite::OptionalExtension;
        let (id, data, other): (i64, String, bool) = self.db.query_row(
            "SELECT id, data, EXISTS(SELECT 1 FROM event_components
                WHERE calendar=?1 AND uid=?4 AND kind='VTODO' AND event_id<>events.id)
             FROM events WHERE calendar=?1 AND url=?2 AND etag=?3",
            params![calendar, url, etag, uid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).optional()?.context("Task changed or was deleted. Refresh the list and try again.")?;
        ensure!(!other, "This task ID appears in multiple resources. Cannot safely change one task.");
        let ical = thurn_ical::ical::parse_for_edit(&data)
            .context("Cannot safely edit this malformed calendar resource.")?;
        Ok(Object { task_key: None, id, calendar, url: url.into(), etag: etag.into(), ical, graph: Default::default() })
    }

    /// Select object IDs first so multiple matching components decode only once.
    /// Pending rows may exist if a different version wrote to the open database.
    pub(crate) fn calendar_matches(&self, cal: i64, lookup: &Lookup<'_>) -> Result<Vec<Object>> {
        let filter = match lookup {
            Lookup::TaskUid(_) => "SELECT event_id FROM event_components WHERE calendar=?1 AND kind='VTODO' AND uid=?2",
            Lookup::Uid(_) => "SELECT event_id FROM event_components WHERE calendar=?1 AND kind='VEVENT' AND uid=?2",
            Lookup::Title(_) => {
                "SELECT event_id FROM event_components WHERE calendar=?1 AND kind='VEVENT' AND summary=?2"
            }
            Lookup::Url(_) => "SELECT id FROM events WHERE calendar=?1 AND url=?2",
            Lookup::Key(_) => {
                "SELECT event_id FROM event_components WHERE calendar=?1 AND uid=?2
                 UNION ALL SELECT event_id FROM event_components WHERE calendar=?1 AND summary=?2
                 UNION ALL SELECT id FROM events WHERE calendar=?1 AND url=?2"
            }
            Lookup::Tasks => "SELECT event_id FROM task_index WHERE calendar=?1",
            Lookup::Range(..) => {
                "SELECT event_id FROM event_components WHERE calendar=?1 AND kind='VEVENT'
                      AND recurring=0 AND ends>=?2 AND starts<?3
                 UNION ALL SELECT event_id FROM event_components WHERE calendar=?1 AND kind='VEVENT' AND recurring=1"
            }
        };
        // A URL already selects the authoritative row, even during batch imports.
        let pending = if matches!(lookup, Lookup::Url(_)) {
            ""
        } else {
            "UNION ALL SELECT p.event_id FROM pending_event_index p CROSS JOIN events e ON e.id=p.event_id WHERE e.calendar=?1"
        };
        let mut stmt = self.db.prepare_cached(&format!(
            "SELECT id,calendar,url,etag,data,graph_versions FROM events WHERE id IN ({filter} {pending})"
        ))?;
        let mut rows = match lookup {
            Lookup::TaskUid(key) | Lookup::Uid(key) | Lookup::Title(key) | Lookup::Key(key) | Lookup::Url(key) => {
                stmt.query(params![cal, key])?
            }
            Lookup::Tasks => stmt.query([cal])?,
            Lookup::Range(from, to) => {
                // Keep civil dates and floating times when the display zone or
                // system zone differs from the zone used during indexing.
                const PAD: i64 = 2 * 86400;
                stmt.query(params![
                    cal,
                    from.instant.as_second() - PAD,
                    to.instant.as_second() + PAD
                ])?
            }
        };
        let mut objects = Vec::new();
        while let Some(row) = rows.next()? {
            let r = ObjectRow::read(row)?;
            let Some(ical) = calendar::parse_ical(&r.data) else {
                continue;
            };
            let matches = match lookup {
                Lookup::TaskUid(uid) => ical.children_named("VTODO").any(|e|e.text("UID")==*uid),
                Lookup::Uid(uid) => ical.children_named("VEVENT").any(|e| e.text("UID") == *uid),
                Lookup::Title(title) => ical
                    .children_named("VEVENT")
                    .any(|e| e.text("SUMMARY").eq_ignore_ascii_case(title)),
                Lookup::Url(key) => r.url == *key,
                Lookup::Key(key) => {
                    r.url == *key
                        || ical.children.iter().any(|e| {
                            matches!(e.name.as_str(), "VEVENT" | "VTODO")
                                && (e.text("UID") == *key || e.text("SUMMARY").eq_ignore_ascii_case(key))
                        })
                }
                Lookup::Tasks => ical.children_named("VTODO").next().is_some(),
                Lookup::Range(..) => true, // occurrences() does the exact overlap and recurrence checks.
            };
            if matches {
                objects.push(Object {
                    task_key: None,
                    graph: r.versions(),
                    id: r.id,
                    calendar: r.collection,
                    url: r.url,
                    etag: r.etag,
                    ical,
                });
            }
        }
        Ok(objects)
    }
}

#[cfg(test)]
mod tests {
    use crate::calendar;
    use super::*;
    use crate::Paths;

    fn profile() -> Result<(tempfile::TempDir, Paths, Store, i64)> {
        let tmp = tempfile::tempdir()?;
        let paths = Paths {
            data_dir: tmp.path().into(),
            config_file: tmp.path().join("config.toml"),
        };
        let store = Store::open(&paths)?;
        let id = store.upsert_calendar("a", "cal", "Calendar", "", false, false)?;
        Ok((tmp, paths, store, id))
    }

    fn event(uid: &str, props: &str) -> String {
        format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:{uid}\r\n{props}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        )
    }

    #[test]
    fn flat_tasks_and_events_remain_editable_after_task_index_migration() -> Result<()> {
        use calendar::{TaskAction, TaskChange, task_items};
        let (_tmp, paths, store, _) = profile()?;
        let cfg = toml::from_str("")?;
        let cal = store.upsert_calendar(crate::config::LOCAL_PIM, "local:old", "Old", "", false, false)?;
        store.set_calendar_components(cal, "VEVENT,VTODO")?;
        let raw = event("meeting", "SUMMARY:Meeting\r\nDTSTART:20270101T100000Z");
        let flat = "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VTODO\nUID:flat\nSUMMARY:Project: Inbox\nDUE;VALUE=DATE:20270101\nEND:VTODO\nEND:VCALENDAR";
        store.put_event(cal, "local:event", "before", &raw)?;
        store.put_event(cal, "local:task", "first", flat)?;
        store.db.execute_batch("DROP TABLE task_index; DELETE FROM migrations WHERE name='task-index-v1'")?;
        drop(store);
        let s = Store::open(&paths)?;
        let lists = calendar::calendars(&s)?;
        let before = task_items(&s, &lists)?.remove(0);
        assert_eq!(before.task.summary, "Project: Inbox");
        assert!(!before.workflow.project && before.task.parent.is_none());
        assert_eq!(before.task.deadline, Some(calendar::TaskDate::Day("2027-01-01".parse()?)));
        let id = before.id();
        let receipt = calendar::save_tasks(&paths, &cfg, &[TaskAction::Change(Box::new(before), TaskChange::SetDone(true))])?;
        drop(s);
        let reopened = Store::open(&paths)?;
        let rows = task_items(&reopened, &lists)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id(), id);
        assert!(rows[0].task.done);
        receipt.undo_local(&paths)?;
        assert!(!task_items(&reopened, &lists)?[0].task.done);
        assert_eq!(reopened.calendar_matches(cal, &Lookup::Uid("meeting"))?.len(), 1);
        let original = reopened.events(Some(cal))?.into_iter().find(|r| r.url == "local:event").unwrap();
        assert_eq!((original.etag.as_str(), original.data), ("before", raw));
        Ok(())
    }

    #[test]
    fn task_migration_and_interrupted_delivery_are_recoverable()->Result<()> {
        let (_tmp,paths,store,cal)=profile()?;
        let data="BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VTODO\nUID:k\nSUMMARY:old\nRELATED-TO:parent\nDUE;VALUE=DATE:20270101\nEND:VTODO\nEND:VCALENDAR";
        store.put_event(cal,"task","r1",data)?;
        store.db.execute_batch("DROP TABLE task_index; DELETE FROM migrations WHERE name='task-index-v1'")?;
        drop(store);
        let store=Store::open(&paths)?;
        let c=calendar::calendars(&store)?.remove(0);
        assert_eq!(store.db.query_row("SELECT parent_uid FROM task_index WHERE status='open' AND due='20270101'",[],|r|r.get::<_,String>(0))?,"parent");
        let o=store.task_source(cal,"task","r1","k")?;
        let op=store.enqueue_task(&c,"k",Some(&o),Some(&data.replace("old","new")), crate::calendar::same_fields)?;
        assert!(store.claim_task(&op)?);
        store.postpone_task(&op,120)?;
        assert!(!Store::open(&paths)?.claim_task(&op)?);
        store.db.execute("UPDATE task_delivery SET retry_at=0 WHERE op=?",[&op])?;
        assert!(store.claim_task(&op)?);
        assert!(!Store::open(&paths)?.claim_task(&op)?);
        assert!(store.discard_task_operation(&op).is_err());
        store.db.execute("UPDATE task_ops SET lease=0",[])?;
        store.drop_calendars("a",&[])?;
        drop(store);
        let store=Store::open(&paths)?;
        let work=store.task_operations(None)?.remove(0);
        assert_eq!(work.state,"uncertain");
        assert!(work.draft.unwrap().contains("SUMMARY:new"));
        assert!(!store.claim_task(&op)?);
        store.discard_task_operation(&op)?;
        assert!(store.task_operations(None)?.is_empty());
        Ok(())
    }

    #[test]
    fn backfill_keeps_originals_and_indexes_components_once() -> Result<()> {
        let (_tmp, paths, store, cal) = profile()?;
        store.db.execute_batch(
            "DROP TRIGGER index_event_insert; DROP TRIGGER index_event_update;
            DROP TABLE pending_event_index; DROP TABLE event_components;
            DELETE FROM migrations WHERE name='event-components-v1'",
        )?;
        let raw = event("One", concat!(
            "SUMMARY:Planning\r\nORGANIZER;CN=Host:mailto:host@example.org\r\n",
            "DTSTART:20270101T100000Z\r\nDURATION:PT1H\r\nRRULE:FREQ=WEEKLY\r\nEND:VEVENT\r\n",
            "BEGIN:VEVENT\r\nUID:One\r\nRECURRENCE-ID:20270108T100000Z\r\nDTSTART:20270109T100000Z\r\nEND:VEVENT\r\n",
            "BEGIN:VTODO\r\nUID:task\r\nSUMMARY:Checklist\r\nEND:VTODO\r\n",
            "BEGIN:VEVENT\r\nUID:Tw\r\n o\r\nDTSTART;VALUE=DATE:20270201"
        )).replace("VERSION:2.0", "VERSION:2.0\r\nUID:calendar-id");
        store.db.execute(
            "INSERT INTO events(calendar,url,etag,data,jmap_json) VALUES (?1,'multi','1',?2,'{}')",
            params![cal, raw],
        )?;
        drop(store);
        for _ in 0..2 {
            let s = Store::open(&paths)?;
            assert_eq!(s.events(Some(cal))?[0].data, raw);
            assert_eq!(s.calendar_matches(cal, &Lookup::Uid("One"))?.len(), 1);
            assert_eq!(s.calendar_matches(cal, &Lookup::Uid("Two"))?.len(), 1);
            assert!(s.calendar_matches(cal, &Lookup::Uid("one"))?.is_empty());
            assert!(s.calendar_matches(cal, &Lookup::Uid("calendar-id"))?.is_empty());
            assert!(s.calendar_matches(cal, &Lookup::Uid("task"))?.is_empty());
            assert_eq!(s.calendar_matches(cal, &Lookup::Tasks)?.len(), 1);
            assert_eq!(s.calendar_matches(cal, &Lookup::Title("PLANNING"))?.len(), 1);
            assert_eq!(s.calendar_matches(cal, &Lookup::Key("checklist"))?.len(), 1);
            let metadata: (String, i64, i64) = s.db.query_row(
                "SELECT organizer,starts,ends-starts FROM event_components WHERE recurring=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            assert_eq!(metadata, ("host@example.org".into(), 1798797600, 3600));
            assert_eq!(
                s.db.query_row("SELECT count(*) FROM event_components", [], |r| r.get::<_, i64>(0))?,
                4
            );
            assert_eq!(
                s.db.query_row("SELECT count(*) FROM pending_event_index", [], |r| r.get::<_, i64>(0))?,
                0
            );
        }
        Ok(())
    }

    #[test]
    fn projection_changes_rollbacks_and_deletions_keep_index_consistent() -> Result<()> {
        let (_tmp, paths, s, cal) = profile()?;
        let data = |uid| event(uid, "DTSTART:20270101T100000Z");
        s.put_jmap_event(cal, "one", "1", &data("old"), "{}")?;
        let id = s.events(Some(cal))?[0].id;
        s.update_jmap_projections(&[(id, "1".into(), data("new"))])?;
        let count = |uid: &str| s.calendar_matches(cal, &Lookup::Uid(uid)).unwrap().len();
        assert_eq!((count("old"), count("new")), (0, 1));
        let failed = s.transaction(|s| -> Result<()> {
            s.put_event(cal, "one", "2", &data("intermediate"))?;
            s.put_event(cal, "one", "3", &data("changed"))?;
            assert_eq!((count("new"), count("changed")), (0, 1));
            anyhow::bail!("abort")
        });
        assert!(failed.unwrap_err().to_string().contains("abort"));
        assert_eq!((count("new"), count("changed")), (1, 0));
        // Another schema-7 writer cannot leave a stale hit, even before reopening.
        s.db.execute("UPDATE events SET data=?1 WHERE id=?2", params![data("external"), id])?;
        assert_eq!((count("new"), count("external")), (0, 1));
        drop(Store::open(&paths)?);
        assert_eq!(count("external"), 1);
        s.put_event(cal, "two", "1", &data("external"))?;
        assert_eq!(count("external"), 2);
        s.delete_event(cal, "one")?;
        assert_eq!(count("external"), 1);
        s.drop_calendars("a", &[])?;
        assert_eq!(
            s.db.query_row("SELECT count(*) FROM event_components", [], |r| r.get::<_, i64>(0))?,
            0
        );
        Ok(())
    }

    #[test]
    fn date_candidates_match_full_expansion_across_zones_and_dst() -> Result<()> {
        let (_tmp, _paths, s, cal) = profile()?;
        for (uid, props) in [
            ("old", "DTSTART:20010101T010000Z"),
            ("future", "DTSTART:20400101T100000Z"),
            ("all-day", "DTSTART;VALUE=DATE:20270314"),
            ("point", "DTSTART:20270314T080000Z"),
            ("long", "DTSTART:20270201T130000Z\r\nDTEND:20270401T130000Z"),
            ("floating", "DTSTART:20270314T013000"),
            (
                "repeat",
                "DTSTART;TZID=America/New_York:20270103T100000\r\nRRULE:FREQ=WEEKLY",
            ),
            ("extra", "DTSTART:20250101T010000Z\r\nRDATE:20270314T150000Z"),
            (
                "moved",
                "DTSTART:20260101T010000Z\r\nRRULE:FREQ=YEARLY\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:moved\r\nRECURRENCE-ID:20270101T010000Z\r\nDTSTART:20270314T110000Z",
            ),
        ] {
            s.put_event(cal, uid, "1", &event(uid, props))?;
        }
        let all = calendar::objects_in(&s, Some(cal))?;
        for zone in ["America/Los_Angeles", "Pacific/Kiritimati", "Europe/Berlin"] {
            let (from, to) = calendar::day_bounds(calendar::zone(zone), jiff::civil::date(2027, 3, 14))?;
            let subset = s.calendar_matches(cal, &Lookup::Range(from, to))?;
            assert!(!subset.iter().any(|o| o.url == "old" || o.url == "future"));
            let expand = |items: &[Object]| {
                calendar::occurrences(items, from, to)
                    .into_iter()
                    .map(|o| (o.uid, o.start, o.end, o.instance))
                    .collect::<Vec<_>>()
            };
            assert_eq!(expand(&subset), expand(&all), "{zone}");
        }
        Ok(())
    }
}
