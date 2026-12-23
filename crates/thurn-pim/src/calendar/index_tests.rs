use crate::{Paths, calendar::{self, Lookup, Object}, store::Store};
use anyhow::Result;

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
    store.test_db().execute_batch("DROP TABLE task_index; DELETE FROM migrations WHERE name='task-index-v1'")?;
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
    store.test_db().execute_batch("DROP TABLE task_index; DELETE FROM migrations WHERE name='task-index-v1'")?;
    drop(store);
    let store=Store::open(&paths)?;
    let c=calendar::calendars(&store)?.remove(0);
    assert_eq!(store.test_db().query_row("SELECT parent_uid FROM task_index WHERE status='open' AND due='20270101'",[],|r|r.get::<_,String>(0))?,"parent");
    let o=store.task_source(cal,"task","r1","k")?;
    let op=store.enqueue_task(&c,"k",Some(&o),Some(&data.replace("old","new")), crate::calendar::same_fields)?;
    assert!(store.claim_task(&op)?);
    store.postpone_task(&op,120)?;
    assert!(!Store::open(&paths)?.claim_task(&op)?);
    store.test_db().execute("UPDATE task_delivery SET retry_at=0 WHERE op=?",[&op])?;
    assert!(store.claim_task(&op)?);
    assert!(!Store::open(&paths)?.claim_task(&op)?);
    assert!(store.discard_task_operation(&op).is_err());
    store.test_db().execute("UPDATE task_ops SET lease=0",[])?;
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
