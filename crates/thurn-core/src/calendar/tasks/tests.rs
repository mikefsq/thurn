use super::*;
use jiff::civil;
use TaskChange::{Delete, SetDone};
use std::slice::from_ref;

fn dav() -> Calendar {
    Calendar {
        id: 1, account: "work".into(), url: "https://dav.example/123/".into(), name: "Inbox".into(),
        color: String::new(), readonly: false, delegated: false, visible: true, sync_enabled: true,
        components: vec!["VEVENT".into(), "VTODO".into()],
        details: Details { service: Service::CalDav, ..Default::default() },
    }
}

fn resource(parts: &str) -> String {
    format!("BEGIN:VCALENDAR\nVERSION:2.0\n{parts}\nEND:VCALENDAR\n")
}

fn item(uid: &str, fields: &str) -> String {
    format!("BEGIN:VTODO\nUID:{uid}\nSUMMARY:Test\n{fields}\nEND:VTODO")
}

fn object(parts: &str) -> Object {
    Object { task_key: None, id: 5, calendar: 1, graph: Default::default(), url: "https://dav.example/123/a.ics".into(),
        etag: "\"old\"".into(), ical: parse_ical(&resource(parts)).unwrap() }
}

#[test]
fn tied_positions_use_the_remote_uid_across_fresh_profiles() {
    let child = |uid, relation| object(&item(uid, &format!("RELATED-TO{relation}:root\nX-APPLE-SORT-ORDER:-7")));
    let objects = [child("z", ""), object(&item("root", "")), child("a", ";RELTYPE=PARENT")];
    for name in ["first", "other", "reinstalled"] {
        let mut list = dav();
        list.account = name.into();
        let rows = tasks(&[list], &objects);
        assert_eq!(rows.iter().map(|t| (t.binding.uid.as_str(), t.depth)).collect::<Vec<_>>(),
            [("root", 0), ("a", 1), ("z", 1)]);
    }
}

#[test]
fn identity_scopes_moves_and_mixed_collection_aliases() -> Result<()> {
    let a = dav();
    let mut b = a.clone();
    b.account = "personal".into();
    let mut o = object(&item("same", ""));
    let selected = |c: &Calendar, o: &Object| tasks(from_ref(c), from_ref(o)).remove(0);
    let task = selected(&a, &o);
    assert_ne!(a.task_list_id(), b.task_list_id());
    assert_ne!(task.binding.id, selected(&b, &o).binding.id);
    assert!(task.binding.moved(b.task_list_id(), "new".into()).is_err());
    o.etag = "\"new\"".into();
    let refreshed = selected(&a, &o);
    assert_eq!(task.binding, refreshed.binding);
    assert_ne!(task.revision, refreshed.revision);
    let mut dest = a.clone();
    dest.url.push_str("another/");
    let moved = task.binding.moved(dest.task_list_id(), "different-id".into())?;
    assert_eq!(task.binding.id, moved.id);
    assert_ne!(task.binding.provider_id, moved.provider_id);
    assert_ne!(task.binding.list, moved.list);
    let mut jmap = a.clone();
    jmap.details.service = Service::Jmap;
    jmap.url = "jmap-account:primary:not-123".into();
    assert!(!jmap.has_tasks());
    assert_ne!(a.task_list_id(), jmap.task_list_id());
    assert_eq!(jmap.shared_task_list("https://dav.example/123", &[a.clone(), b.clone()]), Some(a.task_list_id()));
    assert_eq!(jmap.shared_task_list(&a.url, &[b]), None);
    assert_eq!(jmap.shared_task_list(&a.url, &[a.clone(), a.clone()]), None);
    assert_eq!(jmap.shared_task_list("https://other.example/123", &[a]), None);
    Ok(())
}

#[test]
fn task_support_is_discovered_separately_from_events() {
    let mut c = dav();
    c.components = vec!["VTODO".into()];
    assert!(c.can_create_task() && !c.has_events());
    c.components.clear();
    assert!(!c.has_tasks());
    c.details.component_status = Some(404);
    assert!(c.has_tasks());
    c.details.component_status = Some(403);
    assert!(!c.has_tasks());
    c.details.component_status = Some(404);
    for service in [Service::Graph, Service::Jmap, Service::Feed, Service::Unknown] {
        c.details.service = service;
        assert!(!c.has_tasks());
    }
}

#[test]
fn defer_planning_and_deadline_are_distinct() {
    let task = |fields| tasks(&[dav()], &[object(&item("task", fields))]).remove(0);
    let t = task("DTSTART:20261219T090000\nDUE;VALUE=DATE:20261220");
    assert_eq!(t.start, Some(TaskDate::Time { local: civil::date(2026, 12, 19).at(9, 0, 0, 0), zone: None }));
    assert_eq!(t.deadline, Some(TaskDate::Day(civil::date(2026, 12, 20))));
    assert_eq!(t.planned, None);
    let t = task("DUE;TZID=Europe/Paris:20261220T113000");
    assert_eq!(t.deadline, Some(TaskDate::Time { local: civil::date(2026, 12, 20).at(11, 30, 0, 0), zone: Some("Europe/Paris".into()) }));
    assert!(t.start.is_none() && t.planned.is_none());
}

#[test]
fn completion_indicators_reopen_and_cancellation() -> Result<()> {
    for fields in [
        "STATUS:COMPLETED", "COMPLETED:20261220T090000Z", "PERCENT-COMPLETE:100",
        "STATUS:IN-PROCESS\nCOMPLETED:20261220T090000Z\nPERCENT-COMPLETE:25",
        "STATUS:NEEDS-ACTION\nPERCENT-COMPLETE:100", "STATUS:COMPLETED\nPERCENT-COMPLETE:0",
    ] {
        let mut t = ical::parse(&item("t", fields)).unwrap();
        assert_eq!(state(&t), (true, false), "{fields}");
        set_completion(&mut t, false)?;
        assert_eq!(state(&t), (false, false));
        assert_eq!(t.text("STATUS"), "NEEDS-ACTION");
        assert!(t.get("COMPLETED").is_none());
        assert_eq!(t.text("PERCENT-COMPLETE"), "0");
        set_completion(&mut t, true)?;
        assert_eq!(t.text("STATUS"), "COMPLETED");
        assert_eq!(t.text("PERCENT-COMPLETE"), "100");
        let stamp = t.text("COMPLETED");
        assert!(stamp.ends_with('Z') && parse_stamp(&stamp, Tz::UTC).is_some());
        assert_eq!(stamp, t.text("DTSTAMP"));
        assert_eq!(stamp, t.text("LAST-MODIFIED"));
    }
    let o = object(&item("t", "STATUS:CANCELLED\nCOMPLETED:20261220T090000Z\nPERCENT-COMPLETE:100"));
    let c = dav();
    let t = tasks(from_ref(&c), from_ref(&o)).remove(0);
    assert!(t.cancelled && !t.done);
    for done in [true, false] {
        assert_eq!(replacement(&c, &o, &t, SetDone(done)).unwrap_err().to_string(), CANCELLED);
    }
    assert!(replacement(&c, &o, &t, Delete)?.is_none());
    Ok(())
}

#[test]
fn edit_and_remove_are_distinct_rights() {
    let mut c = dav();
    let o = object(&item("a", ""));
    let t = tasks(from_ref(&c), from_ref(&o)).remove(0);
    c.details.rights = Rights { edit: Some(false), remove: Some(true), rsvp: Some(true), write_own: Some(true), ..Default::default() };
    assert!(c.can_update());
    assert!(replacement(&c, &o, &t, SetDone(true)).is_err());
    assert!(replacement(&c, &o, &t, Delete).unwrap().is_none());
    let two = object(&format!("{}\n{}", item("a", ""), item("b", "")));
    assert!(replacement(&c, &two, &t, Delete).is_err());
    c.details.rights.edit = Some(true);
    c.details.rights.remove = Some(false);
    assert!(replacement(&c, &o, &t, SetDone(true)).is_ok());
    assert!(replacement(&c, &o, &t, Delete).is_err());
    c.details.rights.read = Some(false);
    assert!(replacement(&c, &o, &t, SetDone(true)).is_err());
}

#[test]
fn series_detached_instances_and_ambiguous_ids_are_protected() {
    let c = dav();
    let master = item("x", "DTSTART:20261220T080000Z\nRRULE:FREQ=DAILY\nEXDATE:20261223T080000Z");
    let exception = item("x", "RECURRENCE-ID;TZID=Europe/Berlin:20261221T090000\nDTSTART:20261219T080000Z");
    let full = format!("{master}\n{exception}");
    let split=tasks(from_ref(&c),&[object(&master),object(&exception)]);
    let main=split.iter().find(|t|t.repeat_rule.is_some()).unwrap();
    assert_eq!(main.exceptions,["Excluded · 20261223T080000Z","Changed occurrence · 20261221T090000"]);
    assert!(!main.can_edit_series(&c));
    let moved = main.series_dates("2026-12-19".parse().unwrap()).unwrap();
    assert_eq!(moved[0].to_string(), "2026-12-19");
    let dates = main.series_dates("2026-12-20".parse().unwrap()).unwrap();
    assert_eq!(dates.iter().map(ToString::to_string).collect::<Vec<_>>(),["2026-12-20","2026-12-22","2026-12-24"]);
    let both = tasks(from_ref(&c), &[object(&full)]);
    assert_ne!(both[0].binding.id, both[1].binding.id);
    for parts in [master, exception, full, item("x", "RDATE:20261220T080000Z"),
        format!("{}\n{}", item("x", ""), item("x", "")), item("", ""), item("x", "UID:y")] {
        let o = object(&parts);
        for t in tasks(from_ref(&c), from_ref(&o)) {
            for change in [SetDone(true), SetDone(false), Delete] {
                assert!(replacement(&c, &o, &t, change).is_err(), "{parts}");
            }
        }
    }
}

#[tokio::test]
async fn local_changes_preserve_every_other_component_and_check_the_selected_revision() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let paths = Paths { data_dir: dir.path().into(), config_file: dir.path().join("config.toml") };
    let cfg: Config = toml::from_str("")?;
    let acct = cfg.pim_account(LOCAL_PIM)?;
    let store = Store::open(&paths)?;
    local_pim::create_calendar(&paths, "Tasks", "")?;
    let cals = calendars(&store)?;
    let c = &cals[0];
    let parts = format!("BEGIN:VTIMEZONE\nTZID:Vendor\nBEGIN:STANDARD\nTZOFFSETTO:+0200\nEND:STANDARD\nEND:VTIMEZONE\n{}\n{}\nBEGIN:VEVENT\nUID:event\nSUMMARY:Meeting\nEND:VEVENT",
        item("other", "RRULE:FREQ=DAILY\nATTENDEE;CN=Pat:mailto:p@example.org"),
        item("target", "DTSTART;TZID=Vendor:20261219T090000\nDUE;VALUE=DATE:20261220\nRELATED-TO:parent\nRELATED-TO;RELTYPE=PARENT:p\nRELATED-TO;RELTYPE=CHILD:c\nRELATED-TO;RELTYPE=SIBLING:s\nRELATED-TO;RELTYPE=X-DEPENDS:x\nX-APPLE-SORT-ORDER:-2\nX-EXTRA;X-CUSTOM=\"a:b\":preserve\nSTATUS;X-KEEP=yes:IN-PROCESS\nPERCENT-COMPLETE;X-KEEP=yes:12\nBEGIN:VALARM\nACTION:DISPLAY\nTRIGGER:-PT5M\nEND:VALARM"));
    let data = resource(&parts);
    assert_ne!(parse_ical(&data), ical::parse(&data), "fixture must exercise zone normalization");
    store.put_event(c.id, "local:item", "original", &data)?;
    let read = || -> Result<Task> {
        Ok(tasks(&cals, &lookup(&store, &cals, Lookup::Tasks)?).into_iter().find(|t| t.binding.uid == "target").unwrap())
    };
    let stored = || ical::parse(&store.events(Some(c.id)).unwrap()[0].data).unwrap();
    let t = read()?;
    let detached = resource(&item("target", "RECURRENCE-ID:20261220T090000Z"));
    store.put_event(c.id, "local:detached", "v1", &detached)?;
    assert!(change_task(&acct, &paths, c, &t, Delete).await.unwrap_err().to_string().contains("multiple resources"));
    store.delete_event(c.id, "local:detached")?;
    change_task(&acct, &paths, c, &t, SetDone(true)).await?;
    let mut expected = ical::parse(&data).unwrap();
    let mut saved = stored();
    let changed = &mut saved.children[2];
    assert_eq!(state(changed), (true, false));
    for key in ["DTSTAMP", "LAST-MODIFIED", "COMPLETED"] {
        assert!(changed.text(key).ends_with('Z'));
        changed.remove(key);
    }
    for key in ["STATUS", "PERCENT-COMPLETE"] {
        let p = changed.props.iter_mut().find(|p| p.name == key).unwrap();
        assert_eq!(p.param("X-KEEP"), Some("yes"));
        p.value.clone_from(&expected.children[2].get(key).unwrap().value);
    }
    assert_eq!(saved, expected);
    assert!(change_task(&acct, &paths, c, &t, Delete).await.is_err());
    let reopened = read()?;
    change_task(&acct, &paths, c, &reopened, SetDone(false)).await?;
    assert!(!read()?.done);
    change_task(&acct, &paths, c, &read()?, Delete).await?;
    expected.children.remove(2);
    assert_eq!(stored(), expected);
    let url = create_task(&acct, &paths, c, "Alone", None).await?;
    let task = tasks(&cals, &lookup(&store, &cals, Lookup::Url(&url))?).remove(0);
    change_task(&acct, &paths, c, &task, Delete).await?;
    assert!(lookup(&store, &cals, Lookup::Url(&url))?.is_empty());
    assert_eq!(stored(), expected);
    Ok(())
}

#[test]
fn rewriting_refuses_malformed_or_concatenated_resources() {
    let data = resource(&item("a", ""));
    for invalid in [format!("{data}{data}"), data.replace("END:VTODO", "END:VEVENT"),
        data.replace("SUMMARY:Test", "bad line")] {
        assert!(ical::parse_for_edit(&invalid).is_none());
    }
}

#[tokio::test]
async fn moving_a_local_tree_keeps_identity_and_rolls_back_collisions()->Result<()>{
    let dir=tempfile::tempdir()?;
    let paths=Paths{data_dir:dir.path().into(),config_file:dir.path().join("config.toml")};
    let cfg:Config=toml::from_str("")?;
    let account=cfg.pim_account(LOCAL_PIM)?;
    let store=Store::open(&paths)?;
    for n in ["A","B"]{local_pim::create_calendar(&paths,n,"")?;}
    let lists=calendars(&store)?;
    let (a,b)=(&lists[0],&lists[1]);
    let read=|c:&Calendar|->Result<_>{Ok(tasks(from_ref(c),&lookup(&store,from_ref(c),Lookup::Tasks)?))};
    create_task(&account,&paths,a,"parent",None).await?;
    let parent=read(a)?.remove(0);
    add_task(&account,&paths,a,&TaskEdit{title:Some("child".into()),parent:Some(Some(parent.binding.clone())),..Default::default()}).await?;
    let child=read(a)?.remove(1);
    store.put_event(b.id,"duplicate","1",&resource(&item(&child.binding.uid,"")))?;
    assert!(move_local_tasks(&paths,a,b,&parent).is_err());
    assert_eq!(read(a)?.len(),2);
    store.delete_event(b.id,"duplicate")?;
    move_local_tasks(&paths,a,b,&parent)?;
    let after=read(b)?;
    assert!(read(a)?.is_empty());
    assert_eq!((after[0].binding.id,after[1].binding.id,after[1].depth),(parent.binding.id,child.binding.id,1));
    Ok(())
}

#[test]
fn broken_links_stay_visible_and_only_cycle_members_are_detached() {
    let mut objects = [
        ("leaf", "RELATED-TO:b"), ("b", "RELATED-TO:c"), ("c", "RELATED-TO:a"), ("a", "RELATED-TO:b"),
        ("self", "RELATED-TO:self"), ("orphan", "RELATED-TO:gone"),
        ("multiple", "RELATED-TO:a\nRELATED-TO:b"), ("empty", "RELATED-TO:"),
        ("dup", ""), ("dup", ""), ("ambiguous", "RELATED-TO:dup"),
    ].map(|(id, fields)| object(&item(id, fields)));
    for _ in 0..2 {
        let rows = tasks(&[dav()], &objects);
        assert_eq!(rows.len(), objects.len());
        for row in &rows {
            let id = row.binding.uid.as_str();
            assert_eq!(row.depth, usize::from(id == "leaf"));
            assert_eq!(row.hierarchy_issue, match id {
                "leaf" => None,
                "self" => Some("Task is its own parent"),
                "orphan" => Some("Missing parent"),
                "multiple" => Some("Multiple parents"),
                "empty" => Some("Empty parent ID"),
                "dup" => Some("Missing or duplicate task ID"),
                "ambiguous" => Some("Ambiguous parent ID"),
                _ => Some("Parent cycle"),
            });
            assert_eq!(row.check_change(&dav(), Delete).is_err(), id == "dup");
        }
        objects.reverse();
    }
}

#[test]
fn explicit_repair_replaces_only_parent_links_and_can_be_undone() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let paths = Paths { data_dir: dir.path().into(), config_file: dir.path().join("config.toml") };
    let cfg: Config = toml::from_str("")?;
    let store = Store::open(&paths)?;
    local_pim::create_calendar(&paths, "Tasks", "")?;
    let lists = calendars(&store)?;
    let c = &lists[0];
    let raw = resource(&item("bad", "RELATED-TO:bad\nRELATED-TO;RELTYPE=PARENT:missing\nRELATED-TO;RELTYPE=SIBLING:other\nX-EXTRA:keep"));
    store.put_event(c.id, "local:broken", "v1", &raw)?;
    let row = task_items(&store, &lists)?.remove(0);
    let edit = TaskEdit { parent: Some(None), ..Default::default() };
    let receipt = save_tasks(&paths, &cfg, &[TaskAction::Edit(Box::new(row), edit, Workflow::default())])?;
    let after = task_items(&store, &lists)?.remove(0);
    assert!(after.task.hierarchy_issue.is_none() && after.task.parent.is_none());
    let saved = store.events(Some(c.id))?.remove(0).data;
    assert!(saved.contains("RELATED-TO;RELTYPE=SIBLING:other") && saved.contains("X-EXTRA:keep"));
    receipt.undo_local(&paths)?;
    assert_eq!(task_items(&store, &lists)?[0].task.hierarchy_issue, Some("Multiple parents"));
    Ok(())
}
