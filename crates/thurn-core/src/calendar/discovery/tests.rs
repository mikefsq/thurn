use super::keep_delegated;

#[test]
fn discovery_cannot_prune_a_list_created_while_it_was_running() -> anyhow::Result<()> {
    let (_dir, ctx, store, ..) = crate::sync::maildir_tests::fixture();
    let add = |url: &str| {
        let col = thurn_net::dav::Collection { url: url.into(), components: vec!["VTODO".into()], ..Default::default() };
        store.discover_calendar("test", &super::dav_calendar(&ctx.acct, &col).unwrap(), "")
    };
    add("/removed/")?;
    let before = store.calendars()?;
    let (created, _) = add("/created/")?;
    store.set_state("test", "calendar.created.one", Some("/removed"))?;
    store.set_state("other", "calendar.created.one", Some("/removed"))?;
    store.set_state("test", "calendar.created.two", Some("/created/"))?;
    super::prune_dav(&store, "test", before, vec![])?;
    assert_eq!(store.calendars()?.iter().map(|c| c.id).collect::<Vec<_>>(), [created]);
    assert!(store.state("test", "calendar.created.one")?.is_none());
    assert!(store.state("other", "calendar.created.one")?.is_some());
    assert!(store.state("test", "calendar.created.two")?.is_some());
    Ok(())
}

#[test]
fn failed_delegate_discovery_keeps_cached_delegated_calendars() {
    let row = |id, account: &str, url: &str, delegated| crate::store::CalendarRow {
        id, account: account.into(), url: url.into(), name: String::new(), color: String::new(), ctag: String::new(),
        token: String::new(), readonly: false, delegated, details: Default::default(), visible: true, sync_enabled: true, components: String::new() };
    let cached = [row(1, "a", "/mine/", false), row(2, "a", "/alice/", true), row(3, "a", "/shared/", true),
                  row(4, "b", "/bob/", true), row(5, "a", "/gone/", false)];
    let mut found = vec![
        thurn_net::dav::Collection { url: "/mine/".into(), ..Default::default() },
        thurn_net::dav::Collection { url: "/shared/".into(), ..Default::default() },
    ];
    assert_eq!(keep_delegated(&cached, "a", &mut found), [2]);
    assert!(!found[0].delegated && found[1].delegated);
}

#[test]
fn privileges_apply_to_the_right_collection_and_survive_rediscovery() -> anyhow::Result<()> {
    let (_dir, ctx, store, ..) = crate::sync::maildir_tests::fixture();
    let mut col = thurn_net::dav::Collection { url: "https://example.org/home/work/".into(),
        writable: true, ..Default::default() };
    col.discovery.owned = Some(true);
    col.discovery.direct_child = true;
    col.discovery.parent.names = Some(vec!["bind".into()]);
    col.discovery.privileges.names = Some(vec!["read".into(), "unbind".into(), "write-properties".into(), "read-acl".into()]);
    let save = |col: &thurn_net::dav::Collection| store.discover_calendar("test", &super::dav_calendar(&ctx.acct, col).unwrap(), "").map(|v| v.0);
    let cached = || super::calendars(&store).unwrap().pop().unwrap();
    let id = save(&col)?;
    store.set_calendar_visible(id, false)?;
    let c = cached();
    assert!(c.can_rename() && c.can_remove() && !c.can_edit() && !c.can_add() && !c.can_delete());
    assert_eq!(c.details.rights.read_acl, Some(true));
    assert_eq!(c.details.rights.share, Some(false));
    assert_eq!(c.details.rights.create_calendar, Some(true));

    col.discovery.parent.names = Some(vec!["unbind".into()]);
    col.discovery.privileges.names = Some(vec!["read".into()]);
    assert_eq!(save(&col)?, id);
    let c = cached();
    assert!(c.can_delete() && !c.can_remove() && c.sync_enabled && !c.visible);
    col.discovery.privileges.names = None;
    for status in [None, Some(404), Some(403)] {
        col.discovery.privileges.status = status;
        save(&col)?;
        let c = cached();
        assert_eq!(c.details.privilege_status, status);
        assert_eq!(c.details.rights.edit, None);
        assert_eq!(c.can_edit(), status != Some(403));
    }
    col.discovery.privileges = thurn_net::dav::Privileges { names: Some(vec![]), status: None };
    save(&col)?;
    assert_eq!(cached().details.rights.edit, Some(false));
    col.discovery.privileges.names = Some(vec!["all".into()]);
    col.delegated = true;
    col.discovery.proxy_readonly = true;
    save(&col)?;
    let c = cached();
    assert!(!c.can_add() && !c.can_edit() && !c.can_delete() && !c.can_remove() && !c.can_rename());
    Ok(())
}

#[test]
fn browse_distinguishes_unrestricted_dav_from_failed_or_excluded_task_discovery() {
    let (_dir, ctx, ..) = crate::sync::maildir_tests::fixture();
    let mut acct = ctx.acct.clone();
    let mut col = thurn_net::dav::Collection::default();
    col.discovery.component_status = Some(403);
    assert_eq!(super::dav_calendar(&acct, &col).unwrap().contents(), "Unknown contents");
    col.discovery.component_status = Some(404);
    assert_eq!(super::dav_calendar(&acct, &col).unwrap().contents(), "Events and tasks");
    col.discovery.component_status = None;
    col.components = vec!["VTODO".into()];
    assert_eq!(super::dav_calendar(&acct, &col).unwrap().contents(), "Tasks");
    acct.cal = Some(crate::config::Dav { url: Some("https://apidata.googleusercontent.com/caldav/v2/".into()), ..Default::default() });
    assert!(super::dav_calendar(&acct, &col).is_none());
    col.components.clear();
    col.discovery.component_status = Some(404);
    assert_eq!(super::dav_calendar(&acct, &col).unwrap().contents(), "Events");
}

#[test]
fn sync_choice_is_local_and_survives_lost_access() -> anyhow::Result<()> {
    let (_dir, ctx, store, ..) = crate::sync::maildir_tests::fixture();
    let col = thurn_net::dav::Collection { url:"https://example.org/home/list/".into(), writable:true,
        components:vec!["VEVENT".into(),"VTODO".into()], ..Default::default() };
    let mut remote = super::dav_calendar(&ctx.acct, &col).unwrap();
    let cached = || super::calendars(&store).unwrap().pop().unwrap();
    let (id, _) = store.discover_calendar("test", &remote, "")?;
    let initial = cached();
    store.set_calendar_visible(id, false)?;
    store.set_calendar_sync(&initial, true)?;
    assert_eq!(store.calendar_reminders_since(&initial)?, i64::MIN);
    store.set_calendar_sync(&initial, false)?;
    assert!(store.set_calendar_sync(&initial, false).is_err());
    assert_eq!(store.discover_calendar("test", &remote, "")?, (id,false));
    assert!(!cached().visible && !cached().can_add());
    store.drop_calendars("test", &[])?;
    assert!(!store.discover_calendar("test", &remote, "")?.1);
    let c = cached();
    assert!(!c.sync_enabled && !c.visible);
    store.set_calendar_sync(&c, true)?;
    assert!(store.calendar_reminders_since(&c)? > 0);
    store.set_calendar_state(c.id, "ctag", "token")?;
    remote.details.rights.read = Some(false);
    store.discover_calendar("test", &remote, "")?;
    assert_eq!(store.calendar_reminders_since(&c)?, i64::MAX);
    assert_eq!(store.dav_state(thurn_net::dav::Kind::Calendars,c.id)?, Default::default());
    remote.details.rights.read = Some(true);
    store.discover_calendar("test", &remote, "")?;
    assert!((1..i64::MAX).contains(&store.calendar_reminders_since(&c)?));
    for name in [super::SUBSCRIPTIONS, crate::config::LOCAL_PIM] {
        let mut other = cached();
        other.account = name.into();
        assert!(store.set_calendar_sync(&other, false).is_err());
    }
    Ok(())
}
